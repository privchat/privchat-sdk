//! Simulator-only companion to privchat-app/scripts/client-cluster/ios.
//! Files are confined to the disposable application's Documents directory.
#![cfg(target_os = "ios")]
use privchat_sdk_ffi::{
    ConnectionState, PrivchatClient, PrivchatConfig, ServerEndpoint, TransportProtocol,
};
use std::{fs, path::Path, time::Duration};

#[derive(serde::Deserialize)]
struct Fixture {
    uid: String,
    channel: String,
    initial: String,
    a: u16,
    b: u16,
    user: Option<String>,
    password: Option<String>,
    device: Option<String>,
    restore: bool,
}

type Check = Result<(), Box<dyn std::error::Error>>;

async fn snapshot(sdk: &PrivchatClient, id: u64, head: u64, unread: i32) -> Check {
    let s = sdk.get_channel_sync_state(id, 1).await?;
    if s.local_pts != head || s.server_pts != Some(head) || s.needs_sync || s.unread != unread {
        return Err("inconsistent snapshot".into());
    }
    Ok(())
}

async fn exercise(dir: &Path) -> Check {
    let path = dir.join("fixture");
    let f: Fixture = serde_json::from_slice(&fs::read(&path)?)?;
    fs::remove_file(path)?;
    let id = f.channel.parse::<u64>()?;
    let initial = f.initial.parse::<u64>()?;
    let sdk = PrivchatClient::new(PrivchatConfig {
        endpoints: [f.a, f.b]
            .into_iter()
            .map(|port| ServerEndpoint {
                protocol: TransportProtocol::WebSocket,
                host: "127.0.0.1".into(),
                port,
                path: Some("/gate".into()),
                use_tls: false,
            })
            .collect(),
        connection_timeout_secs: 5,
        data_dir: dir.join("store").to_string_lossy().into_owned(),
        spki_pins: vec![],
    })?;
    let uid = f.uid.parse::<u64>()?;
    if f.restore {
        if f.password.is_some() {
            return Err("unexpected password".into());
        }
        sdk.set_current_uid(f.uid).await?;
        snapshot(&sdk, id, initial, 0).await?;
        fs::write(dir.join("cached"), initial.to_string())?;
        let session = sdk.session_snapshot().await?.ok_or("no session")?;
        if session.user_id != uid {
            return Err("wrong account".into());
        }
        sdk.connect().await?;
        if !matches!(
            sdk.connection_state().await?,
            ConnectionState::Authenticated
        ) {
            sdk.authenticate(uid, session.token, session.device_id)
                .await?;
        }
    } else {
        sdk.connect().await?;
        let auth = sdk
            .login(
                f.user.ok_or("user")?,
                f.password.ok_or("password")?,
                f.device.ok_or("device")?,
            )
            .await?;
        if auth.user_id != uid {
            return Err("wrong login".into());
        }
        sdk.authenticate(uid, auth.token, auth.device_id).await?;
    }
    sdk.run_bootstrap_sync().await?;
    sdk.sync_channel(id, 1).await?;
    if !f.restore {
        sdk.mark_read_to_pts(id, initial).await?;
        snapshot(&sdk, id, initial, 0).await?;
        fs::write(dir.join("ready"), "ready")?;
        while !dir.join("background").exists() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        sdk.enter_background();
        while !dir.join("background-push").exists() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        sdk.sync_channel(id, 1).await?;
        snapshot(&sdk, id, initial, 0).await?;
        fs::copy(dir.join("background-push"), dir.join("push-sync"))?;
        // Terminated by simctl without logout or graceful shutdown.
        std::future::pending::<()>().await;
    }
    let head = initial + 2;
    snapshot(&sdk, id, head, 2).await?;
    let rows = sdk.get_messages(id, 1, 40, 0).await?;
    for text in ["offline-a", "offline-b"] {
        if rows.iter().filter(|row| row.body.text == text).count() != 1 {
            return Err("timeline mismatch".into());
        }
    }
    fs::write(dir.join("recovered"), head.to_string())?;
    sdk.mark_read_to_pts(id, head).await?;
    snapshot(&sdk, id, head, 0).await?;
    fs::write(dir.join("done"), head.to_string())?;
    sdk.shutdown().await?;
    Ok(())
}

#[no_mangle]
pub extern "C" fn pc_sim_recovery() {
    let dir = std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join("Documents");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let result =
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(120), exercise(&dir)).await });
    if !matches!(result, Ok(Ok(()))) {
        let _ = fs::write(dir.join("failed"), "probe failed");
    }
}
