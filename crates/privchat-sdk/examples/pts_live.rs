//! Run with the isolated pts-live.mjs sender; no credentials in argv or output.
use privchat_sdk::{PrivchatConfig, PrivchatSdk, ServerEndpoint, TransportProtocol};
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::time::sleep;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(std::env::var("WEEY_BUSINESS")?);
    let round = std::env::args().nth(1).unwrap().parse::<usize>()?;
    let fixture: Value = serde_json::from_slice(&fs::read(root.join("group.json"))?)?;
    let count = if fixture["cohort"] == true { 1 } else { 20 };
    let keys: Vec<_> = fixture["groups"].as_array().unwrap()[..count]
        .iter()
        .map(|id| (id.as_str().unwrap().parse::<u64>().unwrap(), 2))
        .collect();
    let sdk = PrivchatSdk::new(PrivchatConfig {
        endpoints: vec![ServerEndpoint {
            protocol: TransportProtocol::Tcp,
            host: "127.0.0.1".into(),
            port: 36101,
            path: None,
            use_tls: true,
        }],
        connection_timeout_secs: 10,
        data_dir: root.join(format!("bench{round}")).display().to_string(),
        spki_pins: vec![fixture["pin"].as_str().unwrap().into()],
    });
    sdk.connect().await?;
    let login = sdk
        .login(
            fixture["user"].as_str().unwrap().into(),
            fixture["password"].as_str().unwrap().into(),
            privchat_sdk::new_device_id(),
        )
        .await?;
    sdk.authenticate(login.user_id, login.token, login.device_id)
        .await?;
    sdk.run_bootstrap_sync().await?;
    for &(id, kind) in &keys {
        let _ = sdk.subscribe_channel(id, kind as u8, None).await?;
        sdk.sync_channel(id, kind).await?;
    }
    sdk.start_supervised_sync(30)?;
    sleep(Duration::from_secs(2)).await;
    let baseline = sdk.read_local_channels(keys.clone(), 10).await?;
    let start = Instant::now();
    fs::write(root.join(format!("go{round}")), "bench")?;
    let mut seen = std::collections::HashMap::new();
    let mut switched = false;
    loop {
        let rows = sdk.read_local_channels(keys.clone(), 10).await?;
        let now = start.elapsed().as_micros() as u64;
        for row in &rows {
            let base = baseline.iter().find(|b| b.id == row.id).unwrap();
            for m in &row.messages {
                if base
                    .messages
                    .iter()
                    .any(|b| b.server_message_id == m.server_message_id)
                {
                    continue;
                }
                if let Some(mid) = m.server_message_id {
                    let entry = seen.entry((row.id, mid)).or_insert((now, None));
                    if row.state.local_pts > base.state.local_pts
                        && row.state.server_pts == Some(row.state.local_pts)
                    {
                        entry.1.get_or_insert((now, row.state.local_pts));
                    }
                }
            }
        }
        if round % 2 == 1 && !switched && now >= 500_000 {
            sdk.stop_supervised_sync();
            sleep(Duration::from_millis(500)).await;
            sdk.start_supervised_sync(30)?;
            switched = true;
        }
        let ack = root.join(format!("ack{round}"));
        if ack.exists() {
            let records: Vec<Value> = serde_json::from_slice(&fs::read(ack)?)?;
            let mut samples = Vec::new();
            for r in &records {
                let id = r["id"].as_str().unwrap().parse::<u64>()?;
                let mid = r["mid"].as_str().unwrap().parse::<u64>()?;
                if let Some(&(first, Some((ready, pts)))) = seen.get(&(id, mid)) {
                    assert_eq!(r["pts"].as_u64(), Some(pts));
                    samples.push(ready - first);
                }
            }
            if samples.len() == count && (round % 2 == 0 || switched) || now > 150_000_000 {
                samples.sort_unstable();
                println!(
                    "PTS_RESULT round={round} seen={} samples_us={samples:?}",
                    seen.len()
                );
                assert_eq!(samples.len(), count);
                break;
            }
        }
        sleep(Duration::from_millis(20)).await;
    }
    sdk.shutdown().await;
    Ok(())
}
