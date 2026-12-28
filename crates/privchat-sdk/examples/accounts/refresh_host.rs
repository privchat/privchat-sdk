//! Built-in account host for the loopback soak and token expiry fixtures.
use privchat_protocol::rpc::{
    auth::{AuthRefreshRequest, AuthRefreshResponse},
    routes,
};
use privchat_sdk::{LoginResult, PrivchatSdk, SdkEvent};
use std::sync::Arc;

pub fn expiry_test() -> bool {
    std::env::var_os("PRIVCHAT_TEST_EXPIRED_RECONNECT").is_some()
}

pub fn watch(sdk: &Arc<PrivchatSdk>, login: &LoginResult, key: &str) -> crate::BoxResult<()> {
    if !expiry_test() && std::env::var_os("PRIVCHAT_GROUP_SOAK").is_none() {
        return Ok(());
    }
    if std::env::var("PRIVCHAT_HOST").as_deref() != Ok("127.0.0.1") {
        return Err(std::io::Error::other("refresh fixture requires loopback").into());
    }
    let mut request = AuthRefreshRequest {
        refresh_token: login
            .refresh_token
            .clone()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| std::io::Error::other("refresh credential missing"))?,
        device_id: login.device_id.clone(),
    };
    let uid = login.user_id;
    let key = key.to_owned();
    let mut events = sdk.subscribe_events();
    let weak = Arc::downgrade(sdk);
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(SdkEvent::AccessTokenRefreshNeeded { code: 10002, .. }) => {}
                // A busy group can overrun this observer while it awaits a
                // refresh. Keep consuming later events after a lag notice.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Ok(SdkEvent::ForcedLogout { .. }) | Err(_) => return,
                Ok(_) => continue,
            }
            let Some(client) = weak.upgrade() else { return };
            let Ok(before) = client.session_status().await else {
                return;
            };
            if before.account_uid.as_deref() != Some(uid.to_string().as_str()) {
                return;
            }
            // Never print raw refresh responses or errors that may include credentials.
            let mut retries = 0;
            let response = loop {
                match client
                    .rpc_call_typed::<_, AuthRefreshResponse>(routes::auth::REFRESH, &request)
                    .await
                {
                    Ok(value) => break value,
                    Err(e) if e.is_retryable() && retries < 3 => {
                        tokio::time::sleep(std::time::Duration::from_millis(200 << retries)).await;
                        retries += 1;
                        let Ok(now) = client.session_status().await else {
                            return;
                        };
                        if now.account_uid != before.account_uid
                            || now.session_epoch != before.session_epoch
                        {
                            return;
                        }
                    }
                    Err(e) => {
                        eprintln!("fixture refresh RPC failed for {key} code={}", e.sdk_code());
                        return;
                    }
                }
            };
            if let Some(token) = response.refresh_token.filter(|s| !s.is_empty()) {
                request.refresh_token = token;
            }
            let Ok(current) = client.session_status().await else {
                return;
            };
            if current.account_uid != before.account_uid
                || current.session_epoch != before.session_epoch
            {
                return;
            }
            if client
                .authenticate(uid, response.access_token, request.device_id.clone())
                .await
                .is_err()
            {
                eprintln!("fixture refresh authentication failed");
                return;
            }
            eprintln!("fixture renewed expired access for {key}");
            if expiry_test() {
                let Ok(after) = client.session_status().await else {
                    return;
                };
                if after.account_uid != before.account_uid
                    || after.session_epoch != before.session_epoch + 1
                    || after.state != privchat_sdk::ConnectionState::Authenticated
                {
                    return;
                }
                let Some(dir) = std::env::var_os("PRIVCHAT_RAFT_RECONNECT_DIR") else {
                    return;
                };
                if std::fs::write(
                    std::path::PathBuf::from(dir).join(format!("renewed-{key}")),
                    [],
                )
                .is_err()
                {
                    return;
                }
            }
        }
    });
    Ok(())
}
