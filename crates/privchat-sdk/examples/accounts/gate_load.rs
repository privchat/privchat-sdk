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
        if dir.join("raft").exists() {
            let r = result?;
            let id = r.server_msg_id.ok_or_else(|| Error::other("missing committed id"))?;
            let pts = r.pts.ok_or_else(|| Error::other("missing committed pts"))?;
            std::fs::write(dir.join("ack.tmp"), format!("{id}|{pts}"))?;
            std::fs::rename(dir.join("ack.tmp"), dir.join("ack"))?;
            return Ok(());
        }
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
        if i == 50 && !dir.join("raft").exists() {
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

/// Four concurrent publishers and eight independent receiving devices.
pub async fn group(manager: &mut MultiAccountManager, dir: &Path) -> BoxResult<()> {
    use crate::account_manager::GROUP_SYNC_CHANNEL_TYPE as KIND;
    if std::env::var("PRIVCHAT_HOST").unwrap_or_default() != "127.0.0.1" {
        return Err(Error::other("capacity test requires loopback").into());
    }
    let mut names = vec!["alice".to_string(), "bob".into(), "charlie".into()];
    for n in 3..12 {
        let name = format!("member{n}");
        manager.ensure_account(&name).await?;
        names.push(name);
    }
    let members = names[1..]
        .iter()
        .map(|n| manager.user_id(n))
        .collect::<BoxResult<Vec<_>>>()?;
    let channel = manager
        .create_group("alice", "capacity", members)
        .await?
        .group_id;
    let manager = &*manager;
    let rounds: u32 = std::env::var("PRIVCHAT_GROUP_ROUNDS")?.parse()?;
    let epoch = Instant::now();
    for round in 0..rounds {
        let prefix = format!("cap-{channel}-{round}-");
        let publish = |key: &'static str| {
            let prefix = prefix.clone();
            async move {
                let mut acks = Vec::new();
                for i in 0..25 {
                    let text = format!("{prefix}{key}-{i}");
                    let now = Instant::now();
                    let r = manager.send_text(key, channel, KIND, &text).await?;
                    let (Some(id), Some(pts)) = (r.server_msg_id, r.pts) else {
                        return Err::<_, crate::BoxError>(
                            Error::other(format!("group submit {:?}", r.decision)).into(),
                        );
                    };
                    acks.push((id, pts, now.elapsed().as_micros()));
                }
                Ok(acks)
            }
        };
        let start = Instant::now();
        let (mut rows, b, c, d) = tokio::try_join!(
            publish("alice"),
            publish("bob"),
            publish("charlie"),
            publish("member3")
        )?;
        let submit_ms = start.elapsed().as_millis();
        rows.extend(b);
        rows.extend(c);
        rows.extend(d);
        let ids: HashSet<_> = rows.iter().map(|r| r.0).collect();
        if ids.len() != 100 {
            return Err(Error::other("duplicate message ID").into());
        }
        tokio::time::timeout(Duration::from_secs(60), async {
            for name in &names[4..] {
                let reader = manager
                    .sdk(name)?
                    .local_reader()
                    .await?
                    .ok_or_else(|| Error::other("no reader"))?;
                loop {
                    let messages = reader.messages(channel, KIND.into(), 150, 0).await?;
                    let observed: Vec<_> = messages
                        .iter()
                        .filter(|m| m.content.contains(&prefix))
                        .collect();
                    if observed.len() == 100
                        && observed
                            .iter()
                            .filter_map(|m| m.server_message_id)
                            .collect::<HashSet<_>>()
                            == ids
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
            Ok::<_, crate::BoxError>(())
        })
        .await??;
        std::fs::write(
            dir.join("next"),
            serde_json::to_vec(&(channel, submit_ms, start.elapsed().as_millis(), rows))?,
        )?;
        std::fs::rename(dir.join("next"), dir.join(format!("round-{round}")))?;
        if std::env::var_os("PRIVCHAT_GROUP_SOAK").is_some() && round + 1 < rounds {
            tokio::time::sleep_until(
                (epoch + Duration::from_secs(60 * u64::from(round + 1))).into(),
            )
            .await;
        }
    }
    Ok(())
}
