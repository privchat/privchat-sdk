// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use privchat_protocol::rpc::routes;
use privchat_protocol::rpc::{
    AccountPrivacyGetRequest,
    AccountPrivacyGetResponse,
    AccountPrivacyUpdateRequest,
    AccountPrivacyUpdateResponse,
    AccountProfileUpdateRequest,
    AccountProfileUpdateResponse,
    AccountSearchQueryRequest,
    AccountSearchResponse,
    BlacklistAddRequest,
    BlacklistAddResponse,
    BlacklistCheckRequest,
    BlacklistCheckResponse,
    BlacklistListRequest,
    BlacklistListResponse,
    BlacklistRemoveRequest,
    BlacklistRemoveResponse,
    ChannelHideRequest,
    ChannelHideResponse,
    ChannelMuteRequest,
    ChannelMuteResponse,
    ChannelPinRequest,
    ChannelPinResponse,
    ClientSubmitRequest,
    ClientSubmitResponse,
    FileRequestUploadTokenRequest,
    FileRequestUploadTokenResponse,
    FileUploadCallbackRequest,
    FileUploadCallbackResponse,
    FriendAcceptRequest,
    FriendAcceptResponse,
    FriendApplyRequest,
    FriendApplyResponse,
    FriendCheckRequest,
    FriendCheckResponse,
    FriendPendingRequest,
    FriendPendingResponse,
    FriendRecallRequest,
    FriendRecallResponse,
    FriendRejectRequest,
    FriendRejectResponse,
    FriendRemoveRequest,
    FriendRemoveResponse,
    GetChannelPtsRequest,
    GetChannelPtsResponse,
    GetDifferenceRequest,
    GetDifferenceResponse,
    GetOrCreateDirectChannelRequest,
    GetOrCreateDirectChannelResponse,
    GroupApprovalListRequest,
    GroupApprovalListResponse,
    GroupCreateRequest,
    GroupCreateResponse,
    GroupInfoRequest,
    GroupInfoResponse,
    GroupMemberAddRequest,
    GroupMemberAddResponse,
    GroupMemberLeaveRequest,
    GroupMemberLeaveResponse,
    GroupMemberListRequest,
    GroupMemberListResponse,
    GroupMemberMuteRequest,
    GroupMemberRemoveRequest,
    GroupMemberRemoveResponse,
    GroupMemberUnmuteRequest,
    GroupMuteAllRequest,
    GroupMuteAllResponse,
    GroupQRCodeGetRequest,
    GroupQRCodeGetResponse,
    GroupRoleSetRequest,
    GroupRoleSetResponse,
    GroupSettingsGetRequest,
    GroupSettingsGetResponse,
    GroupSettingsPatch,
    GroupSettingsUpdateRequest,
    GroupSettingsUpdateResponse,
    MessageHistoryGetRequest,
    MessageHistoryResponse,
    MessageReactionAddRequest,
    MessageReactionAddResponse,
    MessageReactionListRequest,
    MessageReactionListResponse,
    MessageReactionRemoveRequest,
    MessageReactionRemoveResponse,
    MessageReactionStatsRequest,
    MessageReactionStatsResponse,
    MessageReadListRequest,
    MessageReadListResponse,
    MessageReadStatsRequest,
    MessageReadStatsResponse,
    MessageRevokeRequest,
    MessageRevokeResponse,
    MessageStatusCountRequest,
    MessageStatusCountResponse,
    MessageStatusReadPtsRequest,
    MessageStatusReadPtsResponse,
    StickerPackageDetailRequest,
    StickerPackageDetailResponse,
    StickerPackageListRequest,
    StickerPackageListResponse,
    // QR_CODE_SPEC v1.3：legacy generate types removed; the v1.3 user_qrcode types
    // come through the same glob (re-exported in protocol/rpc/mod.rs).
    UserQRCodeGetRequest,
    UserQRCodeGetResponse,
    UserQRCodeRefreshRequest,
    UserQRCodeRefreshResponse,
};
use privchat_sdk::{
    PrivchatConfig, PrivchatSdk, ServerEndpoint, SessionSnapshot, TransportProtocol,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::types::AccountConfig;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type BoxResult<T> = Result<T, BoxError>;

static LOCAL_MSG_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_local_message_id() -> u64 {
    let seq = LOCAL_MSG_SEQ.fetch_add(1, Ordering::Relaxed);
    ((now_millis() as u64) << 12) | (seq & 0x0fff)
}

struct ManagedAccount {
    cfg: AccountConfig,
    sdk: Arc<PrivchatSdk>,
}

pub struct MultiAccountManager {
    accounts: HashMap<String, ManagedAccount>,
    direct_channels: HashMap<String, u64>,
    group_channels: HashMap<String, u64>,
    endpoints: Vec<ServerEndpoint>,
    spki_pins: Vec<String>,
    timeout_secs: u64,
    suffix: String,
    pub base_dir: PathBuf,
}

pub const DIRECT_SYNC_CHANNEL_TYPE: u8 = 1;
pub const GROUP_SYNC_CHANNEL_TYPE: u8 = 2;

#[allow(dead_code)]
impl MultiAccountManager {
    pub async fn new() -> BoxResult<Self> {
        let host = std::env::var("PRIVCHAT_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
        if std::env::var_os("PRIVCHAT_CROSS_TRANSPORT_DIR").is_some() && host != "127.0.0.1" {
            return Err(boxed_err("cross-transport fixture must use loopback"));
        }
        let tcp_port = parse_env_u16("PRIVCHAT_TCP_PORT", 9001);
        let quic_port = parse_env_u16("PRIVCHAT_QUIC_PORT", 9001);
        let ws_port = parse_env_u16("PRIVCHAT_WS_PORT", 9080);
        // 网关的 WS 路径是配置项（本地 config.toml 用 /gate），路径不对是 404，
        // 报出来像「连不上」而不是「路径写错」。
        let ws_path = std::env::var("PRIVCHAT_WS_PATH").unwrap_or_else(|_| "/".to_string());

        let mut endpoints = vec![
            ServerEndpoint {
                protocol: TransportProtocol::Quic,
                host: host.clone(),
                port: quic_port,
                path: None,
                use_tls: false,
            },
            ServerEndpoint {
                protocol: TransportProtocol::Tcp,
                host: host.clone(),
                port: tcp_port,
                path: None,
                use_tls: false,
            },
            ServerEndpoint {
                protocol: TransportProtocol::WebSocket,
                host,
                port: ws_port,
                path: Some(ws_path),
                use_tls: false,
            },
        ];

        if let Ok(protocol) = std::env::var("PRIVCHAT_TEST_TRANSPORT") {
            let protocol = match protocol.as_str() {
                "quic" => TransportProtocol::Quic,
                "tcp" => TransportProtocol::Tcp,
                "websocket" => TransportProtocol::WebSocket,
                _ => return Err(boxed_err("invalid PRIVCHAT_TEST_TRANSPORT")),
            };
            endpoints.retain(|endpoint| {
                std::mem::discriminant(&endpoint.protocol) == std::mem::discriminant(&protocol)
            });
        }
        let spki_pins = std::env::var("PRIVCHAT_SPKI_PINS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|pin| !pin.is_empty())
            .map(str::to_owned)
            .collect();
        let timeout_secs = std::env::var("PRIVCHAT_TEST_TIMEOUT_SECS")
            .ok()
            .map(|value| value.parse::<u64>())
            .transpose()?
            .unwrap_or(30);

        let ts = now_millis();
        let base_dir = std::env::temp_dir().join(format!(
            "privchat-rust-accounts-{}-{}",
            ts,
            std::process::id()
        ));
        std::fs::create_dir_all(&base_dir)?;

        let mut manager = Self {
            accounts: HashMap::new(),
            direct_channels: HashMap::new(),
            group_channels: HashMap::new(),
            endpoints,
            spki_pins,
            timeout_secs,
            suffix: String::new(),
            base_dir,
        };

        let suffix = format!("{}{}", ts % 100000, std::process::id());
        manager.suffix = suffix.clone();
        manager.create_and_auth_account("alice", &suffix).await?;
        manager.create_and_auth_account("bob", &suffix).await?;
        manager.create_and_auth_account("charlie", &suffix).await?;

        Ok(manager)
    }

    async fn create_and_auth_account(&mut self, key: &str, suffix: &str) -> BoxResult<()> {
        let username = format!("{}_{}", key, suffix);
        let password = "password123".to_string();
        let device_id = privchat_sdk::new_device_id();
        let data_dir = self.base_dir.join(key);
        std::fs::create_dir_all(&data_dir)?;

        let mut endpoints = self.endpoints.clone();
        if std::env::var_os("PRIVCHAT_CROSS_TRANSPORT_DIR").is_some() {
            let protocol = if key == "alice" {
                TransportProtocol::Quic
            } else {
                TransportProtocol::Tcp
            };
            endpoints.retain(|endpoint| {
                std::mem::discriminant(&endpoint.protocol) == std::mem::discriminant(&protocol)
            });
            if endpoints.len() != 1 {
                return Err(boxed_err("cross-transport fixture requires QUIC and TCP endpoints"));
            }
        }
        let sdk = Arc::new(PrivchatSdk::new(PrivchatConfig {
            endpoints,
            connection_timeout_secs: self.timeout_secs,
            data_dir: data_dir.to_string_lossy().to_string(),
            spki_pins: self.spki_pins.clone(),
        }));

        sdk.connect().await?;
        let login = sdk
            .register(username.clone(), password.clone(), device_id.clone())
            .await?;
        sdk.authenticate(login.user_id, login.token.clone(), login.device_id.clone())
            .await?;
        sdk.run_bootstrap_sync().await?;

        crate::refresh_host::watch(&sdk, &login, key)?;
        let cfg = AccountConfig {
            key: key.to_string(),
            username,
            password,
            user_id: login.user_id,
            token: login.token,
            device_id,
            data_dir: data_dir.to_string_lossy().to_string(),
        };

        self.accounts
            .insert(key.to_string(), ManagedAccount { cfg, sdk });
        Ok(())
    }

    fn account(&self, key: &str) -> BoxResult<&ManagedAccount> {
        self.accounts
            .get(key)
            .ok_or_else(|| boxed_err(format!("account not found: {key}")))
    }

    pub async fn ensure_account(&mut self, key: &str) -> BoxResult<()> {
        if self.accounts.contains_key(key) {
            return Ok(());
        }
        let suffix = self.suffix.clone();
        self.create_and_auth_account(key, &suffix).await
    }

    pub fn account_keys(&self) -> Vec<String> {
        self.accounts.keys().cloned().collect()
    }

    pub fn user_id(&self, key: &str) -> BoxResult<u64> {
        Ok(self.account(key)?.cfg.user_id)
    }

    pub fn username(&self, key: &str) -> BoxResult<String> {
        Ok(self.account(key)?.cfg.username.clone())
    }

    pub fn account_config(&self, key: &str) -> BoxResult<AccountConfig> {
        Ok(self.account(key)?.cfg.clone())
    }

    pub fn sdk(&self, key: &str) -> BoxResult<Arc<PrivchatSdk>> {
        Ok(self.account(key)?.sdk.clone())
    }

    pub async fn verify_all_connected(&self) -> BoxResult<()> {
        for (key, account) in &self.accounts {
            let connected = account.sdk.is_connected().await?;
            if !connected {
                return Err(boxed_err(format!("account {key} not connected")));
            }
            let snap = account.sdk.session_snapshot().await?;
            if snap.is_none() {
                return Err(boxed_err(format!("account {key} has empty session")));
            }
        }
        Ok(())
    }

    pub async fn session_snapshot(&self, key: &str) -> BoxResult<Option<SessionSnapshot>> {
        Ok(self.account(key)?.sdk.session_snapshot().await?)
    }

    pub async fn rpc_typed<Req, Resp>(&self, key: &str, route: &str, req: &Req) -> BoxResult<Resp>
    where
        Req: Serialize,
        Resp: DeserializeOwned,
    {
        let sdk = &self.account(key)?.sdk;
        Ok(sdk.rpc_call_typed(route, req).await?)
    }

    pub async fn search_users(&self, from: &str, query: &str) -> BoxResult<AccountSearchResponse> {
        self.rpc_typed(
            from,
            routes::account_search::QUERY,
            &AccountSearchQueryRequest {
                query: query.to_string(),
                page: Some(1),
                page_size: Some(20),
                from_user_id: 0,
            },
        )
        .await
    }

    /// Search for `to`'s username, then apply using that search as the source.
    ///
    /// This is the flow a real client performs, and it is the only way to get a
    /// `search_session_id` the server will accept. Use it wherever the caller
    /// does not already hold a search hit.
    pub async fn search_then_apply_friend(
        &self,
        from: &str,
        to: &str,
    ) -> BoxResult<FriendApplyResponse> {
        let to_username = self.username(to)?;
        let search = self.search_users(from, &to_username).await?;
        let hit = search
            .users
            .iter()
            .find(|u| u.username == to_username)
            .or_else(|| search.users.first())
            .ok_or_else(|| -> BoxError {
                Box::new(std::io::Error::other(format!(
                    "search user not found: {to_username}"
                )))
            })?;
        self.send_friend_request(from, hit.user_id, hit.search_session_id)
            .await
    }

    /// Apply to add a friend, declaring the source that the server can verify.
    ///
    /// `search_session_id` comes from the `account/search/query` hit that found
    /// this user: the server checks the record belongs to this searcher, names
    /// this target and has not expired. The old `source: "friend"` claim was
    /// self-contradictory (claiming friendship while asking for it) and the
    /// profile-visibility gate rejects it.
    pub async fn send_friend_request(
        &self,
        from: &str,
        to_user_id: u64,
        search_session_id: u64,
    ) -> BoxResult<FriendApplyResponse> {
        let resp: FriendApplyCompat = self
            .rpc_typed(
                from,
                routes::friend::APPLY,
                &FriendApplyRequest {
                    target_user_id: to_user_id,
                    message: Some("hello from accounts example".to_string()),
                    source: Some("search".to_string()),
                    source_id: Some(search_session_id.to_string()),
                    grant_id: None,
                    from_user_id: 0,
                },
            )
            .await?;
        Ok(FriendApplyResponse {
            user_id: resp.user_id,
            username: resp.username,
            status: resp.status,
            added_at: resp.added_at,
            message: resp.message,
        })
    }

    pub async fn pending_friend_requests(&self, key: &str) -> BoxResult<FriendPendingResponse> {
        self.rpc_typed(
            key,
            routes::friend::PENDING,
            &FriendPendingRequest { user_id: 0 },
        )
        .await
    }

    pub async fn accept_friend_request(
        &self,
        to: &str,
        from_user_id: u64,
    ) -> BoxResult<FriendAcceptResponse> {
        self.rpc_typed(
            to,
            routes::friend::ACCEPT,
            &FriendAcceptRequest {
                from_user_id,
                target_user_id: 0,
                message: Some("accepted".to_string()),
            },
        )
        .await
    }

    pub async fn check_friend(&self, key: &str, friend_id: u64) -> BoxResult<FriendCheckResponse> {
        self.rpc_typed(
            key,
            routes::friend::CHECK,
            &FriendCheckRequest {
                friend_id,
                user_id: 0,
            },
        )
        .await
    }

    pub async fn get_or_create_direct_channel(&mut self, from: &str, to: &str) -> BoxResult<u64> {
        let to_user_id = self.user_id(to)?;
        let resp: GetOrCreateDirectChannelResponse = self
            .rpc_typed(
                from,
                routes::channel::DIRECT_GET_OR_CREATE,
                &GetOrCreateDirectChannelRequest {
                    target_user_id: to_user_id,
                    source: Some("accounts-example".to_string()),
                    source_id: Some("phase3".to_string()),
                    user_id: 0,
                },
            )
            .await?;

        self.direct_channels
            .insert(direct_key(from, to), resp.channel_id);
        Ok(resp.channel_id)
    }

    pub fn cached_direct_channel(&self, a: &str, b: &str) -> Option<u64> {
        self.direct_channels.get(&direct_key(a, b)).copied()
    }

    /// 本地 user 表里的一条记录（entity sync 落下来的那份）。
    ///
    /// 「我」页与好友列表读的都是它，不是每次去查服务器——所以断言"页面能显示出
    /// 名字"要看的就是这一份。
    pub async fn local_user(
        &self,
        key: &str,
        user_id: u64,
    ) -> BoxResult<Option<privchat_sdk::StoredUser>> {
        Ok(self.account(key)?.sdk.get_user_by_id(user_id).await?)
    }

    pub async fn list_local_friends(
        &self,
        key: &str,
    ) -> BoxResult<Vec<privchat_sdk::StoredFriend>> {
        Ok(self.account(key)?.sdk.list_friends(200, 0).await?)
    }

    pub async fn refresh_local_views(&self, key: &str) -> BoxResult<()> {
        let sdk = &self.account(key)?.sdk;
        let _ = sdk.sync_entities("friend".to_string(), None).await?;
        let _ = sdk.sync_entities("group".to_string(), None).await?;
        let _ = sdk.sync_entities("channel".to_string(), None).await?;
        let _ = sdk
            .sync_entities("channel_read_cursor".to_string(), None)
            .await?;
        Ok(())
    }

    pub async fn refresh_all_local_views(&self) -> BoxResult<()> {
        for key in ["alice", "bob", "charlie"] {
            self.refresh_local_views(key).await?;
        }
        Ok(())
    }

    pub async fn list_local_channels(
        &self,
        key: &str,
    ) -> BoxResult<Vec<privchat_sdk::StoredChannel>> {
        Ok(self.account(key)?.sdk.list_channels(500, 0).await?)
    }

    pub async fn get_local_channel_extra(
        &self,
        key: &str,
        channel_id: u64,
        channel_type: i32,
    ) -> BoxResult<Option<privchat_sdk::StoredChannelExtra>> {
        Ok(self
            .account(key)?
            .sdk
            .get_channel_extra(channel_id, channel_type)
            .await?)
    }

    pub async fn get_local_channel_unread(
        &self,
        key: &str,
        channel_id: u64,
        channel_type: i32,
    ) -> BoxResult<i32> {
        Ok(self
            .account(key)?
            .sdk
            .get_channel_unread_count(channel_id, channel_type)
            .await?)
    }

    pub async fn list_local_messages(
        &self,
        key: &str,
        channel_id: u64,
        channel_type: i32,
        limit: usize,
    ) -> BoxResult<Vec<privchat_sdk::StoredMessage>> {
        Ok(self
            .account(key)?
            .sdk
            .list_messages(channel_id, channel_type, limit, 0)
            .await?)
    }

    pub fn cache_group_channel(&mut self, name: &str, channel_id: u64) {
        self.group_channels.insert(name.to_string(), channel_id);
    }

    pub fn cached_group_channel(&self, name: &str) -> Option<u64> {
        self.group_channels.get(name).copied()
    }

    pub async fn create_group(
        &self,
        owner: &str,
        name: &str,
        members: Vec<u64>,
    ) -> BoxResult<GroupCreateResponse> {
        self.rpc_typed(
            owner,
            routes::group::CREATE,
            &GroupCreateRequest {
                name: name.to_string(),
                description: Some("accounts example group".to_string()),
                member_ids: Some(members),
                creator_id: 0,
            },
        )
        .await
    }

    pub async fn list_group_members(
        &self,
        key: &str,
        group_id: u64,
    ) -> BoxResult<GroupMemberListResponse> {
        self.rpc_typed(
            key,
            routes::group_member::LIST,
            &GroupMemberListRequest {
                group_id,
                user_id: 0,
                // None = 全量，与协议加分页前的行为一致（smoke 要校验完整名单）。
                limit: None,
                offset: None,
            },
        )
        .await
    }

    pub async fn send_text(
        &self,
        key: &str,
        channel_id: u64,
        channel_type: u8,
        text: &str,
    ) -> BoxResult<ClientSubmitResponse> {
        self.send_text_timed(key, channel_id, channel_type, text)
            .await
            .map(|(response, _, _)| response)
    }

    pub async fn send_text_timed(
        &self,
        key: &str,
        channel_id: u64,
        channel_type: u8,
        text: &str,
    ) -> BoxResult<(ClientSubmitResponse, u128, u128)> {
        let start = std::time::Instant::now();
        let request = self.prepare_text(key, channel_id, channel_type, text).await?;
        let submit = std::time::Instant::now();
        let response = self.rpc_typed(key, routes::sync::SUBMIT, &request).await?;
        Ok((response, (submit - start).as_micros(), submit.elapsed().as_micros()))
    }

    // Tests can hold or replay this exact request without generating another ID.
    pub async fn prepare_text(
        &self,
        key: &str,
        channel_id: u64,
        channel_type: u8,
        text: &str,
    ) -> BoxResult<ClientSubmitRequest> {
        let pts: GetChannelPtsResponse = self
            .rpc_typed(
                key,
                routes::sync::GET_CHANNEL_PTS,
                &GetChannelPtsRequest {
                    channel_id,
                    channel_type,
                },
            )
            .await?;

        Ok(ClientSubmitRequest {
            local_message_id: next_local_message_id(),
            channel_id,
            channel_type,
            last_pts: pts.current_pts,
            command_type: "text".to_string(),
            payload: serde_json::json!({
                "content": text,
                "metadata": serde_json::Value::Null,
            }),
            client_timestamp: now_millis(),
            device_id: None,
        })
    }

    pub async fn message_history(
        &self,
        key: &str,
        channel_id: u64,
        limit: u32,
    ) -> BoxResult<MessageHistoryResponse> {
        self.rpc_typed(
            key,
            routes::message_history::GET,
            &MessageHistoryGetRequest {
                user_id: 0,
                channel_id,
                before_server_message_id: None,
                limit: Some(limit),
            },
        )
        .await
    }

    pub async fn add_reaction(
        &self,
        key: &str,
        server_message_id: u64,
        emoji: &str,
    ) -> BoxResult<MessageReactionAddResponse> {
        self.rpc_typed(
            key,
            routes::message_reaction::ADD,
            &MessageReactionAddRequest {
                server_message_id,
                channel_id: None,
                emoji: emoji.to_string(),
                user_id: 0,
            },
        )
        .await
    }

    pub async fn remove_reaction(
        &self,
        key: &str,
        server_message_id: u64,
        emoji: &str,
    ) -> BoxResult<MessageReactionRemoveResponse> {
        self.rpc_typed(
            key,
            routes::message_reaction::REMOVE,
            &MessageReactionRemoveRequest {
                server_message_id,
                emoji: emoji.to_string(),
                user_id: 0,
            },
        )
        .await
    }

    pub async fn list_reactions(
        &self,
        key: &str,
        server_message_id: u64,
    ) -> BoxResult<MessageReactionListResponse> {
        self.rpc_typed(
            key,
            routes::message_reaction::LIST,
            &MessageReactionListRequest {
                server_message_id,
                user_id: 0,
            },
        )
        .await
    }

    pub async fn mark_read(
        &self,
        key: &str,
        channel_id: u64,
        read_pts: u64,
    ) -> BoxResult<MessageStatusReadPtsResponse> {
        self.rpc_typed(
            key,
            routes::message_status::READ_PTS,
            &MessageStatusReadPtsRequest {
                channel_id,
                read_pts,
                last_read_message_id: None,
                client_visible_pts: None,
            },
        )
        .await
    }

    /// 键集分页版：`after_user_id` 传上一页的 `next_after_user_id`。
    pub async fn read_list_page(
        &self,
        key: &str,
        channel_id: u64,
        server_message_id: u64,
        after_user_id: u64,
        limit: Option<u32>,
    ) -> BoxResult<MessageReadListResponse> {
        self.rpc_typed(
            key,
            routes::message_status::READ_LIST,
            &MessageReadListRequest {
                message_id: server_message_id,
                channel_id,
                after_user_id,
                limit,
            },
        )
        .await
    }

    pub async fn read_list(
        &self,
        key: &str,
        channel_id: u64,
        server_message_id: u64,
    ) -> BoxResult<MessageReadListResponse> {
        self.rpc_typed(
            key,
            routes::message_status::READ_LIST,
            &MessageReadListRequest {
                message_id: server_message_id,
                channel_id,
                after_user_id: 0,
                limit: None,
            },
        )
        .await
    }

    pub async fn blacklist_add(
        &self,
        key: &str,
        blocked_user_id: u64,
    ) -> BoxResult<BlacklistAddResponse> {
        self.rpc_typed(
            key,
            routes::blacklist::ADD,
            &BlacklistAddRequest {
                user_id: 0,
                blocked_user_id,
            },
        )
        .await
    }

    pub async fn blacklist_remove(
        &self,
        key: &str,
        blocked_user_id: u64,
    ) -> BoxResult<BlacklistRemoveResponse> {
        self.rpc_typed(
            key,
            routes::blacklist::REMOVE,
            &BlacklistRemoveRequest {
                user_id: 0,
                blocked_user_id,
            },
        )
        .await
    }

    pub async fn blacklist_check(
        &self,
        key: &str,
        target_user_id: u64,
    ) -> BoxResult<BlacklistCheckResponse> {
        self.rpc_typed(
            key,
            routes::blacklist::CHECK,
            &BlacklistCheckRequest {
                user_id: 0,
                target_user_id,
            },
        )
        .await
    }

    pub async fn blacklist_list_user_ids(&self, key: &str) -> BoxResult<Vec<u64>> {
        let resp: BlacklistListResponse = self
            .rpc_typed(
                key,
                routes::blacklist::LIST,
                &BlacklistListRequest { user_id: 0 },
            )
            .await?;
        Ok(resp.users.into_iter().map(|u| u.blocked_user_id).collect())
    }

    // QR_CODE_SPEC v1.3：`user_qrcode_generate` 已从 server 移除（qr_key 在注册时
    // 自动产生）。v1.3 的 `get` / `refresh` 不再需要客户端传 user_id —— server 从
    // ctx 读出来。

    pub async fn user_qrcode_get(&self, key: &str) -> BoxResult<UserQRCodeGetResponse> {
        self.rpc_typed(
            key,
            routes::user_qrcode::GET,
            &UserQRCodeGetRequest::default(),
        )
        .await
    }

    pub async fn user_qrcode_refresh(&self, key: &str) -> BoxResult<UserQRCodeRefreshResponse> {
        self.rpc_typed(
            key,
            routes::user_qrcode::REFRESH,
            &UserQRCodeRefreshRequest::default(),
        )
        .await
    }

    pub async fn reject_friend_request(
        &self,
        to: &str,
        from_user_id: u64,
    ) -> BoxResult<FriendRejectResponse> {
        self.rpc_typed(
            to,
            routes::friend::REJECT,
            &FriendRejectRequest {
                from_user_id,
                target_user_id: 0,
                message: Some("rejected by accounts example".to_string()),
            },
        )
        .await
    }

    /// F-sync.verify: requester 撤回自己发出的 pending request。
    pub async fn recall_friend_request(
        &self,
        from: &str,
        target_user_id: u64,
    ) -> BoxResult<FriendRecallResponse> {
        self.rpc_typed(
            from,
            routes::friend::RECALL,
            &FriendRecallRequest {
                target_user_id,
                from_user_id: 0,
            },
        )
        .await
    }

    /// F-sync.verify: 读本地 friendships 投影（entity sync 已落本地）。
    /// `outgoing=true` 我发出的；`outgoing=false` 我收到的。
    /// `statuses` 留空 = 默认 0/3/4/5；可传具体集合做过滤。
    pub async fn list_friend_requests(
        &self,
        key: &str,
        outgoing: bool,
        statuses: Vec<i16>,
    ) -> BoxResult<Vec<privchat_sdk::StoredFriend>> {
        let sdk = self.sdk(key)?;
        Ok(sdk.list_friend_requests(outgoing, statuses, 200, 0).await?)
    }

    pub async fn remove_friend(
        &self,
        key: &str,
        friend_id: u64,
    ) -> BoxResult<FriendRemoveResponse> {
        self.rpc_typed(
            key,
            routes::friend::DELETE,
            &FriendRemoveRequest {
                friend_id,
                user_id: 0,
            },
        )
        .await
    }

    pub async fn group_info(&self, key: &str, group_id: u64) -> BoxResult<GroupInfoResponse> {
        let raw: serde_json::Value = self
            .rpc_typed(
                key,
                routes::group::INFO,
                &GroupInfoRequest {
                    group_id,
                    user_id: 0,
                },
            )
            .await?;
        if let Ok(resp) = serde_json::from_value::<GroupInfoResponse>(raw.clone()) {
            return Ok(resp);
        }
        let wrapped = raw.get("group_info").cloned().ok_or_else(|| {
            boxed_err(format!("decode {} missing group_info", routes::group::INFO))
        })?;
        serde_json::from_value(wrapped).map_err(|e| {
            boxed_err(format!(
                "decode {} wrapped group_info failed: {e}",
                routes::group::INFO
            ))
        })
    }

    pub async fn group_member_add(
        &self,
        key: &str,
        group_id: u64,
        user_id: u64,
    ) -> BoxResult<GroupMemberAddResponse> {
        self.rpc_typed(
            key,
            routes::group_member::ADD,
            &GroupMemberAddRequest {
                group_id,
                user_id,
                role: Some("member".to_string()),
                inviter_id: 0,
            },
        )
        .await
    }

    pub async fn group_member_remove(
        &self,
        key: &str,
        group_id: u64,
        user_id: u64,
    ) -> BoxResult<GroupMemberRemoveResponse> {
        self.rpc_typed(
            key,
            routes::group_member::REMOVE,
            &GroupMemberRemoveRequest {
                group_id,
                user_id,
                operator_id: 0,
            },
        )
        .await
    }

    pub async fn group_member_leave(
        &self,
        key: &str,
        group_id: u64,
    ) -> BoxResult<GroupMemberLeaveResponse> {
        self.rpc_typed(
            key,
            routes::group_member::LEAVE,
            &GroupMemberLeaveRequest {
                group_id,
                user_id: 0,
            },
        )
        .await
    }

    pub async fn group_member_mute(
        &self,
        key: &str,
        group_id: u64,
        user_id: u64,
        secs: u64,
    ) -> BoxResult<u64> {
        self.rpc_typed(
            key,
            routes::group_member::MUTE,
            &GroupMemberMuteRequest {
                group_id,
                user_id,
                mute_duration: secs,
                operator_id: 0,
            },
        )
        .await
    }

    pub async fn group_member_unmute(
        &self,
        key: &str,
        group_id: u64,
        user_id: u64,
    ) -> BoxResult<bool> {
        self.rpc_typed(
            key,
            routes::group_member::UNMUTE,
            &GroupMemberUnmuteRequest {
                group_id,
                user_id,
                operator_id: 0,
            },
        )
        .await
    }

    pub async fn group_role_set(
        &self,
        key: &str,
        group_id: u64,
        operator_id: u64,
        user_id: u64,
        role: &str,
    ) -> BoxResult<GroupRoleSetResponse> {
        self.rpc_typed(
            key,
            routes::group_role::SET,
            &GroupRoleSetRequest {
                group_id,
                operator_id,
                user_id,
                role: role.to_string(),
            },
        )
        .await
    }

    pub async fn group_settings_get(
        &self,
        key: &str,
        group_id: u64,
    ) -> BoxResult<GroupSettingsGetResponse> {
        self.rpc_typed(
            key,
            routes::group_settings::GET,
            &GroupSettingsGetRequest {
                group_id,
                user_id: 0,
            },
        )
        .await
    }

    pub async fn group_settings_update(
        &self,
        key: &str,
        group_id: u64,
        operator_id: u64,
        settings: GroupSettingsPatch,
    ) -> BoxResult<GroupSettingsUpdateResponse> {
        self.rpc_typed(
            key,
            routes::group_settings::UPDATE,
            &GroupSettingsUpdateRequest {
                group_id,
                operator_id,
                settings,
            },
        )
        .await
    }

    pub async fn group_mute_all(
        &self,
        key: &str,
        group_id: u64,
        operator_id: u64,
        muted: bool,
    ) -> BoxResult<GroupMuteAllResponse> {
        self.rpc_typed(
            key,
            routes::group_settings::MUTE_ALL,
            &GroupMuteAllRequest {
                group_id,
                operator_id,
                muted,
            },
        )
        .await
    }

    pub async fn group_approval_list(
        &self,
        key: &str,
        group_id: u64,
        operator_id: u64,
    ) -> BoxResult<GroupApprovalListResponse> {
        self.rpc_typed(
            key,
            routes::group_approval::LIST,
            &GroupApprovalListRequest {
                group_id,
                operator_id,
            },
        )
        .await
    }

    // QR_CODE_SPEC v1.3：`group/qrcode/generate` 已移除，现在用 `get`（读永久二维码）+
    // `refresh`（owner/admin 旋转）。
    pub async fn group_qrcode_get(
        &self,
        key: &str,
        group_id: u64,
    ) -> BoxResult<GroupQRCodeGetResponse> {
        self.rpc_typed(
            key,
            routes::group_qrcode::GET,
            &GroupQRCodeGetRequest {
                group_id,
                operator_id: 0,
            },
        )
        .await
    }

    pub async fn channel_pin(
        &self,
        key: &str,
        channel_id: u64,
        pinned: bool,
    ) -> BoxResult<ChannelPinResponse> {
        self.rpc_typed(
            key,
            routes::channel::PIN,
            &ChannelPinRequest {
                user_id: 0,
                channel_id,
                pinned,
            },
        )
        .await
    }

    pub async fn channel_mute(
        &self,
        key: &str,
        channel_id: u64,
        muted: bool,
    ) -> BoxResult<ChannelMuteResponse> {
        self.rpc_typed(
            key,
            routes::channel::MUTE,
            &ChannelMuteRequest {
                user_id: 0,
                channel_id,
                muted,
            },
        )
        .await
    }

    pub async fn channel_hide(&self, key: &str, channel_id: u64) -> BoxResult<ChannelHideResponse> {
        self.rpc_typed(
            key,
            routes::channel::HIDE,
            &ChannelHideRequest {
                user_id: 0,
                channel_id,
            },
        )
        .await
    }

    pub async fn sticker_package_list(&self, key: &str) -> BoxResult<StickerPackageListResponse> {
        self.rpc_typed(
            key,
            routes::sticker::PACKAGE_LIST,
            &StickerPackageListRequest {},
        )
        .await
    }

    pub async fn sticker_package_detail(
        &self,
        key: &str,
        package_id: String,
    ) -> BoxResult<StickerPackageDetailResponse> {
        self.rpc_typed(
            key,
            routes::sticker::PACKAGE_DETAIL,
            &StickerPackageDetailRequest { package_id },
        )
        .await
    }

    pub async fn file_request_upload_token(
        &self,
        key: &str,
        filename: &str,
        size: i64,
        mime: &str,
        file_type: &str,
    ) -> BoxResult<FileRequestUploadTokenResponse> {
        let resp: FileRequestUploadTokenCompat = self
            .rpc_typed(
                key,
                routes::file::REQUEST_UPLOAD_TOKEN,
                &FileRequestUploadTokenRequest {
                    user_id: self.user_id(key)?,
                    filename: Some(filename.to_string()),
                    plaintext_size: size,
                    mime_type: mime.to_string(),
                    file_type: file_type.to_string(),
                    business_type: "message".to_string(),
                    // 这个 smoke 例子自己准备字节，不参与秒传预检。
                    plaintext_sha256: None,
                },
            )
            .await?;
        Ok(FileRequestUploadTokenResponse {
            already_exists: false,
            token: resp.token,
            upload_url: resp.upload_url,
            file_id: resp
                .file_id
                .unwrap_or_else(|| "unknown-file-id".to_string()),
            expires_at: None,
            max_size: None,
            // 这个兼容壳只转发老字段，加密参数由真实服务端下发，这里没有。
            attachment_key: None,
            chunk_plain_size: None,
            total_size: None,
            // 这个假实现只走整包路径，不下发分片方案。
            upload_plan: None,
        })
    }

    pub async fn file_upload_callback(
        &self,
        key: &str,
        file_id: &str,
        status: &str,
    ) -> BoxResult<FileUploadCallbackResponse> {
        self.rpc_typed(
            key,
            routes::file::UPLOAD_CALLBACK,
            &FileUploadCallbackRequest {
                file_id: file_id.to_string(),
                user_id: self.user_id(key)?,
                status: status.to_string(),
            },
        )
        .await
    }

    pub async fn message_revoke(
        &self,
        key: &str,
        channel_id: u64,
        server_message_id: u64,
    ) -> BoxResult<MessageRevokeResponse> {
        self.rpc_typed(
            key,
            routes::message::REVOKE,
            &MessageRevokeRequest {
                server_message_id,
                channel_id,
                user_id: 0,
            },
        )
        .await
    }

    pub async fn message_status_count(
        &self,
        key: &str,
        channel_id: Option<u64>,
    ) -> BoxResult<MessageStatusCountResponse> {
        self.rpc_typed(
            key,
            routes::message_status::COUNT,
            &MessageStatusCountRequest { channel_id },
        )
        .await
    }

    pub async fn message_read_stats(
        &self,
        key: &str,
        channel_id: u64,
        server_message_id: u64,
    ) -> BoxResult<MessageReadStatsResponse> {
        self.rpc_typed(
            key,
            routes::message_status::READ_STATS,
            &MessageReadStatsRequest {
                message_id: server_message_id,
                channel_id,
            },
        )
        .await
    }

    pub async fn reaction_stats(
        &self,
        key: &str,
        server_message_id: u64,
    ) -> BoxResult<MessageReactionStatsResponse> {
        self.rpc_typed(
            key,
            routes::message_reaction::STATS,
            &MessageReactionStatsRequest {
                server_message_id,
                user_id: 0,
            },
        )
        .await
    }

    pub async fn get_difference(
        &self,
        key: &str,
        channel_id: u64,
        channel_type: u8,
        last_pts: u64,
        limit: Option<u32>,
    ) -> BoxResult<GetDifferenceResponse> {
        self.rpc_typed(
            key,
            routes::sync::GET_DIFFERENCE,
            &GetDifferenceRequest {
                channel_id,
                channel_type,
                last_pts,
                limit,
            },
        )
        .await
    }

    pub async fn profile_update(
        &self,
        key: &str,
        display_name: Option<String>,
        bio: Option<String>,
    ) -> BoxResult<AccountProfileUpdateResponse> {
        self.rpc_typed(
            key,
            routes::account_profile::UPDATE,
            &AccountProfileUpdateRequest {
                display_name,
                avatar_url: None,
                bio,
                extra_fields: HashMap::new(),
                user_id: 0,
            },
        )
        .await
    }

    pub async fn privacy_get(&self, key: &str) -> BoxResult<AccountPrivacyGetResponse> {
        self.rpc_typed(
            key,
            routes::privacy::GET,
            &AccountPrivacyGetRequest { user_id: 0 },
        )
        .await
    }

    pub async fn privacy_update(
        &self,
        key: &str,
        allow_receive_message_from_non_friend: Option<bool>,
    ) -> BoxResult<AccountPrivacyUpdateResponse> {
        self.rpc_typed(
            key,
            routes::privacy::UPDATE,
            &AccountPrivacyUpdateRequest {
                allow_add_by_group: None,
                allow_add_by_card: None,
                allow_search_by_phone: None,
                allow_search_by_username: None,
                allow_search_by_email: None,
                allow_search_by_qrcode: None,
                allow_view_by_non_friend: None,
                allow_receive_message_from_non_friend,
                user_id: 0,
            },
        )
        .await
    }

    pub async fn login_with_new_sdk(&self, key: &str, suffix: &str) -> BoxResult<bool> {
        let cfg = self.account_config(key)?;
        let data_dir = self.base_dir.join(format!("{key}_login_{suffix}"));
        std::fs::create_dir_all(&data_dir)?;
        let sdk = PrivchatSdk::new(PrivchatConfig {
            endpoints: self.endpoints.clone(),
            connection_timeout_secs: self.timeout_secs,
            data_dir: data_dir.to_string_lossy().to_string(),
            spki_pins: self.spki_pins.clone(),
        });
        sdk.connect().await?;
        let login = sdk
            .login(
                cfg.username.clone(),
                cfg.password.clone(),
                cfg.device_id.clone(),
            )
            .await?;
        sdk.authenticate(login.user_id, login.token.clone(), login.device_id.clone())
            .await?;
        let ok = sdk
            .session_snapshot()
            .await?
            .map(|s| s.user_id == cfg.user_id)
            .unwrap_or(false);
        let _ = sdk.disconnect().await;
        sdk.shutdown().await;
        Ok(ok)
    }

    /// 在被同设备替换 / 服务端踢下线后，把 manager 持有的主 SDK 重新 connect+login+authenticate 回来，
    /// 供后续 phase 继续用原 Arc<PrivchatSdk>。
    pub async fn restore_primary_session(&mut self, key: &str) -> BoxResult<()> {
        let account = self
            .accounts
            .get_mut(key)
            .ok_or_else(|| boxed_err(format!("account not found: {key}")))?;
        let sdk = account.sdk.clone();
        let cfg = account.cfg.clone();

        if !sdk.is_connected().await.unwrap_or(false) {
            sdk.connect().await?;
        }
        let login = sdk
            .login(
                cfg.username.clone(),
                cfg.password.clone(),
                cfg.device_id.clone(),
            )
            .await?;
        sdk.authenticate(login.user_id, login.token.clone(), login.device_id.clone())
            .await?;
        sdk.run_bootstrap_sync().await?;
        account.cfg.token = login.token;
        Ok(())
    }

    /// 在指定目录上开一个**独立的 SDK 实例**，不接管 manager 里的账号。
    ///
    /// 进程重启在测试里就是这个：同一个 data_dir，换一个新 `PrivchatSdk`。
    /// 内存里的一切都没了，只剩磁盘上真正提交过的东西——outbox 能不能扛住重启，
    /// 只有这样才测得出来。`connect` 为 false 时故意保持离线，用来制造
    /// 「已入队、尚未发送」的那段窗口。
    pub async fn open_detached_sdk(
        &self,
        key: &str,
        data_dir: &Path,
        device_id: &str,
    ) -> BoxResult<Arc<PrivchatSdk>> {
        let cfg = self.account_config(key)?;
        std::fs::create_dir_all(data_dir)?;
        let sdk = Arc::new(PrivchatSdk::new(PrivchatConfig {
            endpoints: self.endpoints.clone(),
            connection_timeout_secs: self.timeout_secs,
            data_dir: data_dir.to_string_lossy().to_string(),
            spki_pins: self.spki_pins.clone(),
        }));
        sdk.connect().await?;
        let login = sdk
            .login(
                cfg.username.clone(),
                cfg.password.clone(),
                device_id.to_string(),
            )
            .await?;
        sdk.authenticate(login.user_id, login.token.clone(), login.device_id.clone())
            .await?;
        sdk.run_bootstrap_sync().await?;
        Ok(sdk)
    }

    pub async fn verify_login_notice_persisted(
        &self,
        key: &str,
        suffix: &str,
    ) -> BoxResult<(bool, String)> {
        let cfg = self.account_config(key)?;
        let data_dir = self.base_dir.join(format!("{key}_login_notice_{suffix}"));
        std::fs::create_dir_all(&data_dir)?;

        let sdk = PrivchatSdk::new(PrivchatConfig {
            endpoints: self.endpoints.clone(),
            connection_timeout_secs: self.timeout_secs,
            data_dir: data_dir.to_string_lossy().to_string(),
            spki_pins: self.spki_pins.clone(),
        });

        let mut details = String::new();
        let mut ok = false;

        let run = async {
            sdk.connect().await?;
            let login_started = now_millis();
            let login = sdk
                .login(
                    cfg.username.clone(),
                    cfg.password.clone(),
                    privchat_sdk::new_device_id(),
                )
                .await?;
            sdk.authenticate(login.user_id, login.token.clone(), login.device_id.clone())
                .await?;
            sdk.run_bootstrap_sync().await?;

            for _ in 0..20 {
                let channels = sdk.list_channels(200, 0).await?;
                if let Some(system_channel) = channels.iter().find(|c| {
                    c.channel_type == 1
                        && (c.channel_name == "1"
                            || c.channel_remark == "1"
                            || c.channel_name == "System Message"
                            || c.channel_remark == "System Message"
                            || c.channel_name == "__system_1__"
                            || c.channel_remark == "__system_1__")
                }) {
                    // Bootstrap initializes entities, not every timeline.
                    // Read the system-channel difference before asserting
                    // that this login's notice is persisted locally.
                    sdk.sync_channel(system_channel.channel_id, system_channel.channel_type)
                        .await?;
                    let messages = sdk
                        .list_messages(
                            system_channel.channel_id,
                            system_channel.channel_type,
                            50,
                            0,
                        )
                        .await?;
                    // 服务端登录提醒实际内容是「您的账号在 {端类型} 登录了。」（见
                    // connect_message_handler::send_login_notice_message_bg）。早期注释里的
                    // 「设备登录了」是旧文案，已不再产生——按 from_uid==1(系统) + 「登录了」
                    // 匹配（欢迎语不含「登录了」，不会误判）。
                    let has_login_notice = messages.iter().any(|m| {
                        m.from_uid == 1 && m.created_at >= login_started && m.content.contains("登录了")
                    });
                    details = format!(
                        "system_channel={} unread={} messages={} has_login_notice={}",
                        system_channel.channel_id,
                        system_channel.unread_count,
                        messages.len(),
                        has_login_notice
                    );
                    if has_login_notice {
                        ok = true;
                        return Ok::<(), BoxError>(());
                    }
                }
                if details.is_empty() {
                    let preview: Vec<String> = channels
                        .iter()
                        .take(6)
                        .map(|c| {
                            format!(
                                "{}:{}:{}:{}",
                                c.channel_id, c.channel_type, c.channel_name, c.channel_remark
                            )
                        })
                        .collect();
                    details = format!(
                        "system channel not matched; local channels={}",
                        preview.join(" | ")
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }

            if details.is_empty() {
                details = "system channel not found".to_string();
            }
            Ok::<(), BoxError>(())
        };

        let run_result = run.await;
        let _ = sdk.disconnect().await;
        sdk.shutdown().await;
        run_result?;
        Ok((ok, details))
    }

    pub async fn cleanup(&self) -> BoxResult<()> {
        for account in self.accounts.values() {
            let _ = account.sdk.disconnect().await;
            account.sdk.shutdown().await;
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct FriendApplyCompat {
    #[serde(deserialize_with = "deserialize_u64_from_string_or_number")]
    user_id: u64,
    username: String,
    status: String,
    #[serde(deserialize_with = "deserialize_u64_from_string_or_number")]
    added_at: u64,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FileRequestUploadTokenCompat {
    token: String,
    upload_url: String,
    file_id: Option<String>,
}

fn deserialize_u64_from_string_or_number<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Number(n) => n
            .as_u64()
            .ok_or_else(|| serde::de::Error::custom("invalid numeric u64")),
        serde_json::Value::String(s) => s
            .parse::<u64>()
            .map_err(|e| serde::de::Error::custom(format!("invalid u64 string: {e}"))),
        _ => Err(serde::de::Error::custom(
            "expected string or number for u64",
        )),
    }
}

fn parse_env_u16(name: &str, default: u16) -> u16 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(default)
}

fn now_millis() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    now.as_millis() as i64
}

fn direct_key(a: &str, b: &str) -> String {
    if a <= b {
        format!("{a}:{b}")
    } else {
        format!("{b}:{a}")
    }
}

fn boxed_err(msg: impl Into<String>) -> BoxError {
    Box::new(std::io::Error::other(msg.into()))
}
