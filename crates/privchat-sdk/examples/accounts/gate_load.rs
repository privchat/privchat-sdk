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
    // Pick a real second channel routed to a different Raft group. This
    // fixture uses the initial partition map, before any live migrations.
    let mut independent = None;
    if dir.join("probe-groups").exists() {
        use crate::account_manager::GROUP_SYNC_CHANNEL_TYPE as KIND;
        let groups: u64 = std::fs::read_to_string(dir.join("probe-groups"))?.parse()?;
        if !(2..=16).contains(&groups) {
            return Err(Error::other("invalid group count for read probe").into());
        }
        let shard = |mut x: u64| {
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
            ((x ^ (x >> 31)) & 4095) % groups
        };
        let peer = manager.user_id("bob")?;
        for _ in 0..24 {
            let group = manager.create_group("alice", "read-probe", vec![peer]).await?;
            let other = group.group_id;
            if shard(other) == shard(channel) {
                continue;
            }
            let seed = manager.send_text("alice", other, KIND, "independent-prefix").await?;
            let id = seed.server_msg_id.ok_or_else(|| Error::other("missing probe id"))?;
            let pos = seed.pts.filter(|p| *p > 0).ok_or_else(|| Error::other("missing probe pts"))?;
            independent = Some((other, id, pos));
            break;
        }
        if independent.is_none() {
            return Err(Error::other("no independent shard found").into());
        }
    }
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
    // Only spread-burst fixtures create the other accounts serially.
    // The parent gives each remaining setup 55 s before signalling go.
    let remaining = match std::fs::read_to_string(dir.join("serialized-remaining")) {
        Ok(raw) => raw.parse::<u64>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e.into()),
    };
    if remaining > 3 {
        return Err(Error::other("invalid serialized worker count").into());
    }
    std::fs::write(dir.join("ready"), "")?;
    tokio::time::timeout(Duration::from_secs(60 + 55 * remaining), async {
        while !dir.join("go").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    if dir.join("interrupt").exists() {
        let recovery_session = if dir.join("check-pg-outage").exists() {
            let sdk = manager.sdk("alice")?;
            let before = sdk.session_status().await?;
            if before.state != privchat_sdk::ConnectionState::Authenticated
                || before.account_uid.is_none()
            {
                return Err(Error::other("outage requires authenticated Alice").into());
            }
            Some((sdk, before))
        } else {
            None
        };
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
                if dir.join("check-pending-retry").exists() {
                    use privchat_protocol::rpc::sync::{ClientSubmitRequest, ClientSubmitResponse, ServerDecision};
                    let route = privchat_protocol::rpc::routes::sync::SUBMIT;
                    let mut retry = ClientSubmitRequest {
                        local_message_id: r.local_message_id, channel_id: channel,
                        channel_type: DIRECT_SYNC_CHANNEL_TYPE, last_pts: pts - 1,
                        command_type: "text".into(),
                        payload: serde_json::json!({"content":"gate-interrupt","metadata":null}),
                        client_timestamp: r.server_timestamp, device_id: None,
                    };
                    let again: ClientSubmitResponse = tokio::time::timeout(
                        Duration::from_secs(3), manager.rpc_typed("alice",route,&retry)
                    ).await??;
                    if !matches!(again.decision,ServerDecision::Accepted)
                        || again.server_msg_id != Some(id) || again.pts != Some(pts)
                        || again.local_message_id != r.local_message_id || r.local_message_id == 0
                        || again.server_timestamp != r.server_timestamp || again.has_gap
                        || again.current_pts != pts {
                        return Err(Error::other("pending replay did not return original receipt").into());
                    }
                    if let Some((other,_,pos)) = independent {
                        retry.channel_id = other;
                        retry.channel_type = crate::account_manager::GROUP_SYNC_CHANNEL_TYPE;
                        retry.last_pts = pos;
                        let conflict: BoxResult<ClientSubmitResponse> = tokio::time::timeout(
                            Duration::from_secs(3),manager.rpc_typed("alice",route,&retry)
                        ).await?;
                        let err = conflict.err().ok_or_else(||Error::other("pending claim crossed channels"))?;
                        if !matches!(err.downcast_ref::<privchat_sdk::Error>(),
                            Some(privchat_sdk::Error::Server { code, message })
                            if *code == privchat_protocol::ErrorCode::InvalidParams.code()
                                && message == "client claim belongs to another timeline") {
                            return Err(err);
                        }
                    }
                    // Exercise the direct protocol with the original RPC claim.
                    // The harness still holds the SQL transaction open and
                    // independently verifies that the registry has no row.
                    let sdk = manager.sdk("alice")?;
                    let mut events = sdk.subscribe_events();
                    let local = sdk.create_local_message_queued(
                        privchat_sdk::NewMessage {
                            channel_id: channel,
                            channel_type: i32::from(DIRECT_SYNC_CHANNEL_TYPE),
                            from_uid: manager.user_id("alice")?,
                            message_type: 0,
                            content: "gate-interrupt".into(),
                            searchable_word: String::new(),
                            setting: 0,
                            extra: String::new(),
                            mime_type: None,
                            media_downloaded: false,
                            thumb_status: 0,
                        },
                        Some(r.local_message_id), "message", Vec::new(), None,
                    ).await?;
                    tokio::time::timeout(Duration::from_secs(3), async {
                        loop {
                            if let privchat_sdk::SdkEvent::MessageSendStatusChanged {
                                message_id, status, server_message_id, error_code,
                            } = events.recv().await? {
                                if message_id == local && matches!(status, 2 | 3) {
                                    if (status, server_message_id, error_code) != (2, Some(id), None) {
                                        return Err(Error::other("wire retry lost pending RPC claim").into());
                                    }
                                    return Ok::<(), Box<dyn std::error::Error + Send + Sync>>(());
                                }
                            }
                        }
                    }).await??;
                    std::fs::write(dir.join("pending-retry-ok"),format!("{id}|{pts}"))?;
                }
                if let Some((other, expected, pos)) = independent {
                    use crate::account_manager::GROUP_SYNC_CHANNEL_TYPE as KIND;
                    let other_head: GetChannelPtsResponse = manager.rpc_typed(
                        "alice",
                        privchat_protocol::rpc::routes::sync::GET_CHANNEL_PTS,
                        &GetChannelPtsRequest { channel_id: other, channel_type: KIND },
                    ).await?;
                    let page = manager.get_difference("alice", other, KIND, pos - 1, Some(1)).await?;
                    if other_head.current_pts != pos || page.current_pts != pos || page.has_more
                        || page.commits.len() != 1 || page.commits[0].pts != pos
                        || page.commits[0].server_msg_id != expected
                        || page.commits[0].content["content"] != "independent-prefix"
                    {
                        return Err(Error::other("independent shard read mismatch").into());
                    }
                    use privchat_protocol::rpc::sync::{
                        BatchGetChannelPtsRequest, BatchGetChannelPtsResponse, ChannelIdentifier,
                    };
                    let foreign = manager.cached_direct_channel("bob", "charlie")
                        .ok_or_else(|| Error::other("missing foreign DM"))?;
                    let batch = BatchGetChannelPtsRequest {
                        channels: [(other, KIND), (foreign, DIRECT_SYNC_CHANNEL_TYPE),
                            (channel, DIRECT_SYNC_CHANNEL_TYPE), (other, KIND)]
                            .into_iter().map(|(channel_id, channel_type)| ChannelIdentifier {
                                channel_id, channel_type,
                            }).collect(),
                    };
                    let route = privchat_protocol::rpc::routes::sync::BATCH_GET_CHANNEL_PTS;
                    let response: BatchGetChannelPtsResponse =
                        manager.rpc_typed("alice", route, &batch).await?;
                    let observed: Vec<_> = response.channel_pts_map.iter()
                        .map(|c| (c.channel_id,c.channel_type,c.current_pts)).collect();
                    if observed != [(other,KIND,pos),(channel,DIRECT_SYNC_CHANNEL_TYPE,pts),(other,KIND,pos)] {
                        return Err(Error::other("batch PTS visibility, order or pending head mismatch").into());
                    }
                    // Charlie cannot see either the pending DM or the independent group.
                    let outsider: BatchGetChannelPtsResponse =
                        manager.rpc_typed("charlie", route, &batch).await?;
                    if outsider.channel_pts_map.len()!=1 || outsider.channel_pts_map[0].channel_id!=foreign {
                        return Err(Error::other("batch PTS leaked a private head").into());
                    }
                    if dir.join("check-independent-write").exists() {
                        let sent = manager.send_text("bob", other, KIND, "independent-write").await?;
                        let mid = sent.server_msg_id.ok_or_else(|| Error::other("missing independent ACK"))?;
                        if sent.pts != Some(pos + 1) {
                            return Err(Error::other("independent PTS did not advance exactly once").into());
                        }
                        let seen = manager.get_difference("alice", other, KIND, pos, Some(1)).await?;
                        if seen.current_pts != pos + 1 || seen.has_more || seen.commits.len() != 1
                            || seen.commits[0].server_msg_id != mid || seen.commits[0].pts != pos + 1
                            || seen.commits[0].content["content"] != "independent-write" {
                            return Err(Error::other("independent write not readable").into());
                        }
                        std::fs::write(dir.join("independent-ack"), mid.to_string())?;
                    }
                    std::fs::write(dir.join("batch-ok"), format!("{channel}|{pts}|{other}|{pos}"))?;
                    std::fs::write(dir.join("probe-ok"), format!("{channel}|{other}|{expected}|{pos}"))?;
                }
                std::fs::write(dir.join("read.tmp"), format!("{id}|{pts}"))?;
                std::fs::rename(dir.join("read.tmp"), dir.join("read-ok"))?;
                if dir.join("check-barrier").exists() {
                    // A failed write preflight must leave the multiplexed Gate
                    // usable. Read the acknowledged suffix again as the peer.
                    // Without a durable claim a new proposal must still wait for SQL.
                    use privchat_protocol::rpc::sync::{ClientSubmitRequest,ClientSubmitResponse};
                    let unkeyed = ClientSubmitRequest {
                        local_message_id: 0, channel_id: channel, channel_type: DIRECT_SYNC_CHANNEL_TYPE,
                        last_pts: pts, command_type: "text".into(),
                        payload: serde_json::json!({"content":"blocked-submit","metadata":null}),
                        client_timestamp: r.server_timestamp, device_id: None,
                    };
                    let blocked = manager.rpc_typed::<_,ClientSubmitResponse>(
                        "alice",privchat_protocol::rpc::routes::sync::SUBMIT,&unkeyed,
                    );
                    tokio::pin!(blocked);
                    let peers = async {
                        use privchat_protocol::rpc::sync::{
                            BatchGetChannelPtsRequest, BatchGetChannelPtsResponse, ChannelIdentifier,
                        };
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        let sibling = manager.get_difference(
                            "bob", channel, DIRECT_SYNC_CHANNEL_TYPE, pts - 1, Some(1),
                        ).await?;
                        if sibling.current_pts != pts || sibling.commits.len() != 1
                            || sibling.commits[0].server_msg_id != id {
                            return Err(Error::other("peer could not read during blocked submit").into());
                        }
                        let outsider: BatchGetChannelPtsResponse = manager.rpc_typed(
                            "charlie", privchat_protocol::rpc::routes::sync::BATCH_GET_CHANNEL_PTS,
                            &BatchGetChannelPtsRequest {
                                channels: vec![ChannelIdentifier {
                                    channel_id: channel, channel_type: DIRECT_SYNC_CHANNEL_TYPE,
                                }],
                            },
                        ).await?;
                        if !outsider.channel_pts_map.is_empty() {
                            return Err(Error::other("blocked submit exposed private head").into());
                        }
                        BoxResult::<()>::Ok(())
                    };
                    tokio::select! {
                        biased;
                        _ = &mut blocked => return Err(Error::other("peer reads did not precede barrier refusal").into()),
                        result = tokio::time::timeout(Duration::from_secs(4), peers) => result??,
                    }
                    let error = blocked.await.err()
                        .ok_or_else(|| Error::other("blocked proposal unexpectedly succeeded"))?;
                    if !matches!(error.downcast_ref::<privchat_sdk::Error>(),
                        Some(privchat_sdk::Error::Server { code, message })
                            if *code == privchat_protocol::ErrorCode::ServiceUnavailable.code()
                                && message == "Regional read barrier unavailable")
                    {
                        return Err(error);
                    }
                    for account in ["alice", "bob"] {
                        let reread = manager
                            .get_difference(account, channel, DIRECT_SYNC_CHANNEL_TYPE, pts - 1, Some(1))
                            .await?;
                        if reread.current_pts != pts || reread.has_more
                            || reread.commits.len() != 1
                            || reread.commits[0].server_msg_id != id
                            || reread.commits[0].pts != pts
                            || reread.commits[0].canonical_event != page.commits[0].canonical_event
                        {
                            return Err(Error::other("barrier refusal changed pending timeline").into());
                        }
                    }
                    let mut suffix = vec![];
                    for offset in 1..=3u64 {
                        let author = if offset == 2 { "bob" } else { "alice" };
                        let sent = manager.send_text(author,channel,DIRECT_SYNC_CHANNEL_TYPE,
                            &format!("pending-sequence-{offset}")).await?;
                        let mid = sent.server_msg_id.ok_or_else(|| Error::other("missing tail ACK"))?;
                        if sent.pts != Some(pts+offset) || sent.local_message_id == 0 {
                            return Err(Error::other("pending channel PTS discontinuity").into());
                        }
                        suffix.push((mid,pts+offset));
                    }
                    let seen = manager.get_difference("bob",channel,DIRECT_SYNC_CHANNEL_TYPE,pts,Some(3)).await?;
                    if seen.current_pts != pts+3 || seen.has_more || seen.commits.len()!=3 ||
                        seen.commits.iter().enumerate().any(|(i,c)|
                            (c.server_msg_id,c.pts)!=suffix[i] || c.content["content"]!=format!("pending-sequence-{}",i+1)) {
                        return Err(Error::other("pending sequence not readable").into());
                    }
                    std::fs::write(dir.join("sequence-ok"),serde_json::to_vec(&suffix)?)?;
                    std::fs::write(dir.join("barrier.tmp"), format!("{id}|{pts}"))?;
                    std::fs::rename(dir.join("barrier.tmp"), dir.join("barrier-ok"))?;
                }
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
                    if let Some((sdk, before)) = recovery_session {
                        tokio::time::timeout(Duration::from_secs(90), async {
                            while !dir.join("pg-restored").exists() {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }).await?;
                        // Gate registration can precede the SDK reconnect timer.
                        // Wait only for the original session. Never replay a send.
                        use privchat_sdk::ConnectionState;
                        let started = Instant::now();
                        tokio::time::timeout(Duration::from_secs(15), async {
                            loop {
                                let status = sdk.session_status().await?;
                                if status.session_epoch != before.session_epoch
                                    || matches!(status.state, ConnectionState::Terminated | ConnectionState::Shutdown)
                                    || (status.account_uid.is_some() && status.account_uid != before.account_uid)
                                {
                                    return Err(Error::other("outage replaced the sender session").into());
                                }
                                if status.state == ConnectionState::Authenticated
                                    && status.account_uid == before.account_uid
                                {
                                    return Ok::<_, crate::BoxError>(());
                                }
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }).await??;
                        eprintln!("outage sender authenticated after {} ms", started.elapsed().as_millis());
                        let next = manager
                            .send_text("alice", channel, DIRECT_SYNC_CHANNEL_TYPE, "after-pg-outage")
                            .await?;
                        let next_id = next.server_msg_id.ok_or_else(|| Error::other("missing recovery id"))?;
                        if next_id == id || next.pts != Some(pts + 1) {
                            return Err(Error::other("non-contiguous recovery ACK").into());
                        }
                        let both = manager
                            .get_difference("alice", channel, DIRECT_SYNC_CHANNEL_TYPE, pts - 1, Some(2))
                            .await?;
                        if both.current_pts != pts + 1 || both.has_more || both.commits.len() != 2
                            || both.commits[0].canonical_event != page.commits[0].canonical_event
                            || both.commits[1].server_msg_id != next_id || both.commits[1].pts != pts + 1
                        {
                            return Err(Error::other("post-outage difference mismatch").into());
                        }
                        std::fs::write(dir.join("after-outage"), format!("{next_id}|{}", pts + 1))?;
                    }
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
        let (r, read_us, submit_us) = if i == 15 && dir.join("freeze-probe").exists() {
            use privchat_protocol::rpc::sync::ClientSubmitResponse;
            let req = manager.prepare_text("alice", channel, DIRECT_SYNC_CHANNEL_TYPE, &text).await?;
            let wait_flag = |name: &'static str| async move {
                tokio::time::timeout(Duration::from_secs(8), async {
                    while !dir.join(name).exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }).await
            };
            std::fs::write(dir.join("head-ready"), channel.to_string())?;
            wait_flag("submit-now").await?;
            let submit = Instant::now();
            let send = || manager.rpc_typed::<_, ClientSubmitResponse>(
                "alice", privchat_protocol::rpc::routes::sync::SUBMIT, &req,
            );
            let response = match send().await {
                Ok(r) => r,
                Err(e) if dir.join("freeze-timeout").exists() && matches!(
                    e.downcast_ref::<privchat_sdk::Error>(),
                    Some(privchat_sdk::Error::Server { code, message })
                        if *code == privchat_protocol::ErrorCode::ServiceUnavailable.code()
                            && message == "Msg ingress busy"
                ) => {
                    std::fs::write(dir.join("refused.tmp"), format!("{}|{}|{}|{}",
                        channel, req.local_message_id, req.last_pts, submit.elapsed().as_millis()))?;
                    std::fs::rename(dir.join("refused.tmp"), dir.join("refused"))?;
                    wait_flag("retry-now").await?;
                    let ack = send().await?;
                    std::fs::write(dir.join("retry-acked"), "")?;
                    wait_flag("projected").await?;
                    let replay = send().await?;
                    if !matches!(ack.decision, privchat_protocol::rpc::sync::ServerDecision::Accepted)
                        || !matches!(replay.decision, privchat_protocol::rpc::sync::ServerDecision::Accepted)
                        || ack.local_message_id != req.local_message_id || ack.pts != Some(req.last_pts + 1)
                        || ack.server_msg_id.is_none() || replay.local_message_id != ack.local_message_id
                        || replay.pts != ack.pts || replay.server_msg_id != ack.server_msg_id
                        || replay.server_timestamp != ack.server_timestamp {
                        return Err(Error::other(format!(
                            "retry receipt changed after route thaw local={} pts={} id={} replay_local={} replay_pts={} replay_id={} timestamp={} delta_ms={}",
                            ack.local_message_id == req.local_message_id, ack.pts == Some(req.last_pts + 1),
                            ack.server_msg_id.is_some(), replay.local_message_id == ack.local_message_id,
                            replay.pts == ack.pts, replay.server_msg_id == ack.server_msg_id,
                            replay.server_timestamp == ack.server_timestamp, replay.server_timestamp - ack.server_timestamp
                        )).into());
                    }
                    std::fs::write(dir.join("replayed.tmp"), format!("{}|{}|{}",
                        ack.server_msg_id.unwrap(), req.last_pts + 1, ack.server_timestamp))?;
                    std::fs::rename(dir.join("replayed.tmp"), dir.join("replayed"))?;
                    ack
                }
                Err(e) => return Err(e),
            };
            (response, (submit - t).as_micros(), submit.elapsed().as_micros())
        } else {
            manager.send_text_timed("alice", channel, DIRECT_SYNC_CHANNEL_TYPE, &text).await?
        };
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

// An expired reconnect hands authentication back to refresh_host. Wait only
// before the first submission, never replay a possibly committed request.
async fn await_soak_sender(manager: &MultiAccountManager, key: &str) -> BoxResult<()> {
    use privchat_sdk::ConnectionState;
    let sdk = manager.sdk(key)?;
    let expected = manager.user_id(key)?.to_string();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = sdk.session_status().await?;
            if matches!(status.state, ConnectionState::Terminated | ConnectionState::Shutdown)
                || status.account_uid.as_ref().is_some_and(|uid| uid != &expected)
            {
                return Err::<(), crate::BoxError>(Error::other("soak sender session lost").into());
            }
            if status.state == ConnectionState::Authenticated
                && status.account_uid.as_ref() == Some(&expected)
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| Error::other(format!("soak sender {key} authentication timeout")))?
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
                    // Charge recovery to both first-message and batch latency.
                    if soak && i == 0 {
                        await_soak_sender(manager, key).await?;
                    }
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
