//! Optional local-only acceptance workload for the isolated server harness.
use crate::account_manager::{MultiAccountManager, DIRECT_SYNC_CHANNEL_TYPE};
use crate::BoxResult;
use std::collections::HashSet;
use std::io::Error;
use std::path::Path;
use std::time::{Duration, Instant};

pub async fn run(manager: &MultiAccountManager, dir: &Path) -> BoxResult<()> {
    if std::env::var("PRIVCHAT_HOST").unwrap_or_default() != "127.0.0.1" {
        return Err(Error::other("gate load requires explicit loopback host").into());
    }
    let channel = manager
        .cached_direct_channel("alice", "bob")
        .ok_or_else(|| Error::other("phase2 required"))?;
    let prefix = format!("gate-load-{channel}-");
    std::fs::write(dir.join("ready"), "")?;
    tokio::time::timeout(Duration::from_secs(60), async {
        while !dir.join("go").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    if dir.join("interrupt").exists() {
        let result = manager
            .send_text("alice", channel, DIRECT_SYNC_CHANNEL_TYPE, "gate-interrupt")
            .await;
        if let Ok(r) = result {
            if r.server_msg_id.is_some()
                || r.pts.is_some()
                || !matches!(
                    r.decision,
                    privchat_protocol::rpc::ServerDecision::Rejected { .. }
                )
            {
                return Err(Error::other("success ACK for interrupted transaction").into());
            }
        }
        std::fs::write(dir.join("no-ack"), "")?;
        return Ok(());
    }
    let mut rows = Vec::new();
    let mut ids = HashSet::new();
    let mut last = None;
    for i in 0..100 {
        if i == 50 {
            // The harness rejects this exact event at the outbox insert.
            if let Ok(r) = manager
                .send_text("alice", channel, DIRECT_SYNC_CHANNEL_TYPE, "gate-rollback")
                .await
            {
                if r.server_msg_id.is_some()
                    || r.pts.is_some()
                    || !matches!(
                        r.decision,
                        privchat_protocol::rpc::ServerDecision::Rejected { .. }
                    )
                {
                    return Err(Error::other("rollback returned successful ACK").into());
                }
            }
        }
        let text = format!("{prefix}{i}");
        let t = Instant::now();
        let r = manager
            .send_text("alice", channel, DIRECT_SYNC_CHANNEL_TYPE, &text)
            .await?;
        let micros = t.elapsed().as_micros();
        let (Some(id), Some(pts)) = (r.server_msg_id, r.pts) else {
            return Err(Error::other(format!("missing ACK at {i}: {:?}", r.decision)).into());
        };
        if !ids.insert(id) || last.is_some_and(|p| pts != p + 1) {
            return Err(Error::other("duplicate ID or PTS gap").into());
        }
        last = Some(pts);
        rows.push((id, pts, micros));
    }
    std::fs::write(dir.join("acks.tmp"), serde_json::to_vec(&rows)?)?;
    std::fs::rename(dir.join("acks.tmp"), dir.join("acks"))?;
    // Exercise the foreground read path during background reconnect repair.
    let mut previous = None;
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let rows = manager
                .list_local_messages("bob", channel, DIRECT_SYNC_CHANNEL_TYPE.into(), 200)
                .await?;
            let observed: Vec<_> = rows
                .iter()
                .filter(|m| m.content.contains(&prefix))
                .collect();
            if previous != Some(observed.len()) {
                eprintln!("local messages: {}", observed.len());
                previous = Some(observed.len());
            }
            if observed.len() == ids.len()
                && observed
                    .iter()
                    .filter_map(|m| m.server_message_id)
                    .collect::<HashSet<_>>()
                    == ids
            {
                return Ok::<_, crate::BoxError>(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await??;
    std::fs::write(dir.join("verified"), "")?;
    Ok(())
}
