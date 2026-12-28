//! Local multi-Gate failover fixture. Each SDK process owns a distinct DM.
use crate::account_manager::{MultiAccountManager, DIRECT_SYNC_CHANNEL_TYPE as KIND};
use crate::BoxResult;
use privchat_sdk::ConnectionState;
use std::{
    fs,
    io::Error,
    path::Path,
    time::{Duration, Instant},
};

async fn wait(dir: &Path, name: &str) -> BoxResult<()> {
    tokio::time::timeout(Duration::from_secs(90), async {
        while !dir.join(name).exists() {
            tokio::time::sleep(Duration::from_millis(20)).await
        }
    })
    .await?;
    Ok(())
}

fn publish(dir: &Path, name: &str, value: String) -> BoxResult<()> {
    let temp = dir.join(format!("{name}.tmp"));
    fs::write(&temp, value)?;
    fs::rename(temp, dir.join(name))?;
    Ok(())
}

pub async fn run(manager: &MultiAccountManager, dir: &Path) -> BoxResult<()> {
    if std::env::var("PRIVCHAT_HOST").as_deref() != Ok("127.0.0.1") {
        return Err(Error::other("requires loopback").into());
    }
    let channel = manager
        .cached_direct_channel("alice", "bob")
        .ok_or_else(|| Error::other("missing DM"))?;
    let sdk = manager.sdk("alice")?;
    let before = sdk.session_status().await?;
    if before.state != ConnectionState::Authenticated || before.account_uid.is_none() {
        return Err(Error::other("missing original session").into());
    }
    let seed = manager
        .send_text("alice", channel, KIND, "storm-prefix")
        .await?;
    let start = seed
        .pts
        .filter(|v| *v > 0)
        .ok_or_else(|| Error::other("missing durable prefix"))?;
    let read = manager.mark_read("bob", channel, start).await?;
    if read.last_read_pts != start {
        return Err(Error::other("read prefix mismatch").into());
    }
    let bob = manager.user_id("bob")?;
    publish(dir, "ready", format!("{channel}|{bob}|{start}"))?;
    wait(dir, "go").await?;
    let result = manager
        .send_text("alice", channel, KIND, "storm-pending")
        .await?;
    let id = result
        .server_msg_id
        .filter(|v| *v > 0)
        .ok_or_else(|| Error::other("missing ACK"))?;
    if result.pts != Some(start + 1) {
        return Err(Error::other("pending PTS gap").into());
    }
    let verify = || async {
        let page = manager
            .get_difference("alice", channel, KIND, start, Some(1))
            .await?;
        if page.has_more
            || page.current_pts != start + 1
            || page.commits.len() != 1
            || page.commits[0].pts != start + 1
            || page.commits[0].server_msg_id != id
            || page.commits[0].content["content"] != "storm-pending"
        {
            return Err(Error::other("pending suffix changed").into());
        }
        Ok::<_, crate::BoxError>(())
    };
    verify().await?;
    publish(dir, "pending", format!("{channel}|{id}|{}", start + 1))?;
    wait(dir, "cut").await?;
    // Explicit host reauthentication advances the epoch exactly once.
    // Ordinary transport restoration must keep its original epoch.
    let expected_epoch = before.session_epoch + u64::from(crate::refresh_host::expiry_test());
    let mut disconnected = false;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let status = sdk.session_status().await?;
        if !(before.session_epoch..=expected_epoch).contains(&status.session_epoch)
            || status.account_uid.is_some() && status.account_uid != before.account_uid
            || matches!(
                status.state,
                ConnectionState::Terminated | ConnectionState::Shutdown
            )
        {
            return Err(Error::other("replaced original session").into());
        }
        if status.state != ConnectionState::Authenticated {
            disconnected = true;
        }
        if disconnected
            && status.session_epoch == expected_epoch
            && status.state == ConnectionState::Authenticated
            && status.account_uid == before.account_uid
        {
            break;
        }
        if Instant::now() >= deadline {
            return Err(Error::other("reauthentication timeout").into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if crate::refresh_host::expiry_test() {
        tokio::time::timeout(Duration::from_secs(20), async {
            for key in ["alice", "bob", "charlie"] {
                wait(dir, &format!("renewed-{key}")).await?;
            }
            Ok::<_, crate::BoxError>(())
        })
        .await??;
    }
    publish(dir, "authenticated", String::new())?;
    let t = Instant::now();
    verify().await?;
    publish(dir, "difference", t.elapsed().as_micros().to_string())?;
    let t = Instant::now();
    let after = manager
        .send_text("alice", channel, KIND, "storm-after")
        .await?;
    if after.pts != Some(start + 2) || after.server_msg_id.is_none_or(|v| v == 0 || v == id) {
        return Err(Error::other("post-failover ACK mismatch").into());
    }
    publish(
        dir,
        "recovered",
        format!(
            "{}|{}|{}",
            after.server_msg_id.unwrap(),
            start + 2,
            t.elapsed().as_micros()
        ),
    )
}
