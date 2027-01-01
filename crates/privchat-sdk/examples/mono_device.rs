//! Disposable test accounts only. Input and output are private files, never argv credentials.
use privchat_sdk::{PrivchatConfig, PrivchatSdk, ServerEndpoint, TransportProtocol};
use std::{fs, path::Path, time::Duration};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::args().nth(1).expect("private test directory");
    run(Path::new(&root)).await
}

pub async fn run(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let path = dir.join("input");
    let input = fs::read_to_string(&path)?;
    fs::remove_file(path)?;
    let [host, port, name, password, channel, pin]: [&str; 6] = input
        .lines()
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "bad fixture")?;
    let (channel, kind) = match channel.strip_prefix("group:") {
        Some(id) => (id, 2u8),
        None => (channel, 1u8),
    };
    let id = channel.parse::<u64>()?;
    let sdk = PrivchatSdk::new(PrivchatConfig {
        endpoints: vec![ServerEndpoint {
            protocol: TransportProtocol::Tcp,
            host: host.into(),
            port: port.parse()?,
            path: None,
            use_tls: true,
        }],
        connection_timeout_secs: 10,
        data_dir: dir.join("db").display().to_string(),
        spki_pins: vec![pin.to_owned()],
    });
    sdk.connect().await?;
    let login = sdk
        .login(name.into(), password.into(), privchat_sdk::new_device_id())
        .await?;
    sdk.authenticate(login.user_id, login.token.clone(), login.device_id.clone())
        .await?;
    sdk.run_bootstrap_sync().await?;
    sdk.subscribe_channel(id, kind, None).await?;
    for _ in 0..1800 {
        if kind == 2 && dir.join("pause").exists() {
            fs::remove_file(dir.join("pause"))?;
            sdk.disconnect().await?;
            fs::write(dir.join("paused"), "1")?;
            for _ in 0..900 {
                if dir.join("resume").exists() || dir.join("done").exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            fs::remove_file(dir.join("resume"))?;
            sdk.connect().await?;
            sdk.authenticate(login.user_id, login.token.clone(), login.device_id.clone())
                .await?;
            sdk.run_bootstrap_sync().await?;
            sdk.subscribe_channel(id, kind, None).await?;
        }
        if dir.join("reply").exists() {
            fs::remove_file(dir.join("reply"))?;
            sdk.send_link_message(privchat_sdk::LinkMessageInput {
                channel_id: id,
                channel_type: kind.into(),
                from_uid: login.user_id,
                url: "https://example.org/mono".into(),
                ..Default::default()
            })
            .await?;
        }
        let page = sdk
            .read_local_channels(vec![(id, kind.into())], 40)
            .await?
            .remove(0);
        let mut ids = page
            .messages
            .iter()
            .map(|m| m.server_message_id.unwrap_or(m.message_id).to_string())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        let state = (page.state.local_pts, page.state.unread, ids);
        fs::write(dir.join("next"), serde_json::to_vec(&state)?)?;
        fs::rename(dir.join("next"), dir.join("state"))?;
        if dir.join("done").exists() {
            sdk.shutdown().await;
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err("device probe deadline".into())
}
