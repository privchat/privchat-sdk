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
    if dir.join("pending-read").exists() {
        let seed = manager
            .send_text("alice", channel, DIRECT_SYNC_CHANNEL_TYPE, "prior-prefix")
            .await?;
        if seed.pts.is_none() {
            return Err(Error::other("missing seed pts").into());
        }
    }
    if dir.join("archive-cursor").exists() {
        std::fs::write(dir.join("local-bob"), manager.user_id("bob")?.to_string())?;
    }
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
            let id = r
                .server_msg_id
                .ok_or_else(|| Error::other("missing committed id"))?;
            let pts = r.pts.ok_or_else(|| Error::other("missing committed pts"))?;
            std::fs::write(dir.join("ack.tmp"), format!("{id}|{pts}"))?;
            std::fs::rename(dir.join("ack.tmp"), dir.join("ack"))?;
            if dir.join("pending-read").exists() {
                use privchat_protocol::rpc::sync::{GetChannelPtsRequest, GetChannelPtsResponse};
                let head: GetChannelPtsResponse = manager.rpc_typed(
                    "alice",
                    privchat_protocol::rpc::routes::sync::GET_CHANNEL_PTS,
                    &GetChannelPtsRequest { channel_id: channel, channel_type: DIRECT_SYNC_CHANNEL_TYPE },
                ).await?;
                if head.current_pts != pts {
                    return Err(Error::other("pending channel head mismatch").into());
                }
                let page = manager
                    .get_difference("alice", channel, DIRECT_SYNC_CHANNEL_TYPE, pts - 1, Some(1))
                    .await?;
                if page.current_pts != pts
                    || page.has_more
                    || page.commits.len() != 1
                    || page.commits[0].pts != pts
                    || page.commits[0].server_msg_id != id
                    || page.commits[0].content["content"] != "gate-interrupt"
                {
                    return Err(Error::other("pending difference mismatch").into());
                }
                if pts <= 1 {
                    return Err(Error::other("no persisted prefix").into());
                }
                {
                    let first = manager
                        .get_difference(
                            "alice",
                            channel,
                            DIRECT_SYNC_CHANNEL_TYPE,
                            pts - 2,
                            Some(1),
                        )
                        .await?;
                    if first.current_pts != pts
                        || !first.has_more
                        || first.commits.len() != 1
                        || first.commits[0].pts != pts - 1
                    {
                        return Err(Error::other("pending pagination mismatch").into());
                    }
                    let merged = manager
                        .get_difference(
                            "alice",
                            channel,
                            DIRECT_SYNC_CHANNEL_TYPE,
                            pts - 2,
                            Some(2),
                        )
                        .await?;
                    if merged.current_pts != pts
                        || merged.has_more
                        || merged.commits.len() != 2
                        || merged.commits[0].pts != pts - 1
                        || merged.commits[0].content["content"] != "prior-prefix"
                        || merged.commits[1].server_msg_id != id
                    {
                        return Err(Error::other("mixed difference mismatch").into());
                    }
                }
                std::fs::write(dir.join("read.tmp"), format!("{id}|{pts}"))?;
                std::fs::rename(dir.join("read.tmp"), dir.join("read-ok"))?;
                if dir.join("check-compaction").exists() {
                    tokio::time::timeout(Duration::from_secs(20), async {
                        while !dir.join("compacted").exists() {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    })
                    .await?;
                    let after = manager
                        .get_difference(
                            "alice",
                            channel,
                            DIRECT_SYNC_CHANNEL_TYPE,
                            pts - 1,
                            Some(1),
                        )
                        .await?;
                    if after.current_pts != pts
                        || after.has_more
                        || after.commits.len() != 1
                        || after.commits[0].server_msg_id != id
                        || after.commits[0].pts != pts
                        || after.commits[0].canonical_event != page.commits[0].canonical_event
                    {
                        return Err(Error::other("checkpoint changed pending difference").into());
                    }
                    std::fs::write(dir.join("read.tmp"), format!("{id}|{pts}"))?;
                    std::fs::rename(dir.join("read.tmp"), dir.join("compacted-read"))?;
                }
            }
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
    let mut rpc_times = Vec::with_capacity(100);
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
        let (r, read_us, submit_us) = manager
            .send_text_timed("alice", channel, DIRECT_SYNC_CHANNEL_TYPE, &text)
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
        rpc_times.push((read_us, submit_us));
    }
    std::fs::write(dir.join("acks.tmp"), serde_json::to_vec(&rows)?)?;
    std::fs::rename(dir.join("acks.tmp"), dir.join("acks"))?;
    std::fs::write(dir.join("rpc-times"), serde_json::to_vec(&rpc_times)?)?;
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
    if dir.join("archive-cursor").exists() {
        let pts = last.ok_or_else(|| Error::other("missing cursor target"))?;
        let result = manager.mark_read("bob", channel, pts).await?;
        if result.last_read_pts != pts {
            return Err(Error::other("archive cursor mismatch").into());
        }
        let user = manager.user_id("bob")?;
        std::fs::write(dir.join("cursor"), format!("{user}|{channel}|{pts}"))?;
        let group = manager.create_group("alice", "archive-group", vec![user]).await?;
        if group.member_count != 2 || !group.failed_member_ids.is_empty() {
            return Err(Error::other("archive group incomplete").into());
        }
        let owner = manager.user_id("alice")?;
        manager.group_settings_update(
            "alice", group.group_id, owner,
            serde_json::from_value(serde_json::json!({
                "description": "archive description",
                "announcement": "archive announcement",
                "max_members": 37,
                "allow_search": false
            }))?,
        ).await?;
        let settings = manager.group_settings_get("bob", group.group_id).await?.settings;
        if settings.max_members != 37 || settings.allow_search
            || settings.announcement.as_deref() != Some("archive announcement")
            || settings.description.as_deref() != Some("archive description")
        {
            return Err(Error::other("archive settings mismatch").into());
        }
        std::fs::write(dir.join("created-group"), group.group_id.to_string())?;
        let peer: u64 = std::fs::read_to_string(dir.join("remote-bob"))?.parse()?;
        let direct: privchat_protocol::rpc::channel::GetOrCreateDirectChannelResponse = manager
            .rpc_typed(
                "alice",
                privchat_protocol::rpc::routes::channel::DIRECT_GET_OR_CREATE,
                &serde_json::json!({"target_user_id":peer,"source":"archive-pair"}),
            ).await?;
        if !direct.created {
            return Err(Error::other("archive pair already existed").into());
        }
        std::fs::write(dir.join("created-direct"), direct.channel_id.to_string())?;
        let bob = manager.user_id("bob")?;
        let charlie = manager.user_id("charlie")?;
        manager.remove_friend("bob", charlie).await?;
        manager.privacy_update("charlie", Some(false)).await?;
        use privchat_protocol::rpc::{device::DevicePushPreferenceResponse, routes::device};
        let prefs: DevicePushPreferenceResponse = manager
            .rpc_typed("charlie", device::PUSH_PREFERENCE_UPDATE,
                &serde_json::json!({"show_preview": false, "global_mute": true}))
            .await?;
        if prefs.show_preview || !prefs.global_mute {
            return Err(Error::other("archive push preferences mismatch").into());
        }
        let device = manager.account_config("charlie")?.device_id;
        let _: serde_json::Value = manager
            .rpc_typed("charlie", device::PUSH_UPDATE,
                &serde_json::json!({"device_id": device, "vendor": "apns", "apns_armed": false,
                                    "locale": "zh-Hans", "push_sound": false}))
            .await?;
        let logout: serde_json::Value = manager
            .rpc_typed("charlie", privchat_protocol::rpc::routes::auth::LOGOUT,
                &serde_json::json!({}))
            .await?;
        if logout["success"] != true {
            return Err(Error::other("archive logout failed").into());
        }
        std::fs::write(dir.join("deleted-friends"), format!("{bob},{charlie}"))?;
    }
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
    let soak = std::env::var_os("PRIVCHAT_GROUP_SOAK").is_some();
    let epoch = Instant::now();
    for round in 0..rounds {
        let prefix = format!("cap-{channel}-{round}-");
        if soak { eprintln!("soak batch={round} stage=submit"); }
        let publish = |key: &'static str| {
            let prefix = prefix.clone();
            async move {
                let mut acks = Vec::new();
                for i in 0..25 {
                    let text = format!("{prefix}{key}-{i}");
                    let now = Instant::now();
                    let (r, read_us, write_us) = manager.send_text_timed(key, channel, KIND, &text).await?;
                    let (Some(id), Some(pts)) = (r.server_msg_id, r.pts) else {
                        return Err::<_, crate::BoxError>(
                            Error::other(format!("group submit {:?}", r.decision)).into(),
                        );
                    };
                    acks.push((id, pts, now.elapsed().as_micros(), read_us, write_us));
                    if soak && acks.len() % 5 == 0 {
                        eprintln!("soak batch={round} sender={key} acks={}", acks.len());
                    }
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
            for (index, name) in names[4..].iter().enumerate() {
                if soak { eprintln!("soak batch={round} reader={index} stage=verify"); }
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
        if soak && round + 1 < rounds {
            tokio::time::sleep_until(
                (epoch + Duration::from_secs(60 * u64::from(round + 1))).into(),
            )
            .await;
        }
    }
    Ok(())
}
