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

use std::sync::mpsc;
use std::thread;

type TimelineResult = (Vec<(UpsertRemoteMessageInput, TimelineApply)>, Vec<Option<u64>>);

use tokio::sync::oneshot;

use crate::local_store::{LocalAccountEntry, LocalStore, StoragePaths, TimelineApply, UserAvatarCacheRow};
use crate::{
    Error, LoginResult, MentionInput, NewMessage, PendingTimelineMutation, Result, SessionSnapshot,
    StoredBlacklistEntry, StoredChannel, StoredChannelExtra, StoredChannelMember, StoredFriend,
    StoredGroup, StoredGroupMember, StoredMessage, StoredMessageExtra, StoredMessageReaction,
    StoredReminder, StoredUser, UnreadMentionCount, UpsertBlacklistInput, UpsertChannelExtraInput,
    UpsertChannelInput, UpsertChannelMemberInput, UpsertFriendInput, UpsertGroupInput,
    UpsertGroupMemberInput, UpsertMessageReactionInput, UpsertReminderInput,
    UpsertRemoteMessageInput, UpsertRemoteMessageResult, UpsertUserInput,
};

enum StorageCmd {
    LocalRead(Box<dyn FnOnce(&LocalStore) + Send>),
    SaveLogin {
        uid: String,
        login: LoginResult,
        resp: oneshot::Sender<Result<()>>,
    },
    SetBootstrapCompleted {
        uid: String,
        completed: bool,
        resp: oneshot::Sender<Result<()>>,
    },
    LoadSession {
        uid: String,
        resp: oneshot::Sender<Result<Option<SessionSnapshot>>>,
    },
    ClearSession {
        uid: String,
        resp: oneshot::Sender<Result<()>>,
    },
    LoadBootstrapCompleted {
        uid: String,
        resp: oneshot::Sender<Result<bool>>,
    },
    CommitAuthenticated {
        user_id: u64,
        access_token: String,
        device_id: String,
        resp: oneshot::Sender<Result<bool>>,
    },
    LoadAccessToken {
        uid: String,
        resp: oneshot::Sender<Result<Option<String>>>,
    },
    LoadCurrentUid {
        resp: oneshot::Sender<Result<Option<String>>>,
    },
    SaveCurrentUid {
        uid: String,
        resp: oneshot::Sender<Result<()>>,
    },
    SaveAccountDisplayName {
        uid: String,
        display_name: Option<String>,
        username: Option<String>,
        login_mode: Option<String>,
        login_identifier: Option<String>,
        resp: oneshot::Sender<Result<()>>,
    },
    ClearCurrentUid {
        resp: oneshot::Sender<Result<()>>,
    },
    WipeUserFull {
        uid: String,
        resp: oneshot::Sender<Result<()>>,
    },
    ListLocalAccounts {
        queued: std::time::Instant,
        resp: oneshot::Sender<Result<(Option<String>, Vec<LocalAccountEntry>)>>,
    },
    CreateLocalMessage {
        local_message_id: u64,
        input: NewMessage,
        resp: oneshot::Sender<Result<u64>>,
    },
    GetMessageById {
        message_id: u64,
        resp: oneshot::Sender<Result<Option<StoredMessage>>>,
    },
    ApplyTimelineBatch {
        rows: Vec<(UpsertRemoteMessageInput, bool)>,
        receipts: Vec<(u64, u64)>,
        resp: oneshot::Sender<Result<TimelineResult>>,
    },
    UpsertRemoteMessageWithResult {
        input: UpsertRemoteMessageInput,
        resp: oneshot::Sender<Result<UpsertRemoteMessageResult>>,
    },
    BatchUpsertRemoteMessages {
        inputs: Vec<UpsertRemoteMessageInput>,
        resp: oneshot::Sender<Vec<Result<UpsertRemoteMessageResult>>>,
    },
    ListMessages {
        channel_id: u64,
        channel_type: i32,
        limit: usize,
        offset: usize,
        resp: oneshot::Sender<Result<Vec<StoredMessage>>>,
    },
    MaxMessagePts {
        channel_id: u64,
        channel_type: i32,
        resp: oneshot::Sender<Result<u64>>,
    },
    UpsertChannel {
        input: UpsertChannelInput,
        resp: oneshot::Sender<Result<()>>,
    },
    UpsertChannelBatch {
        input: Vec<UpsertChannelInput>,
        resp: oneshot::Sender<Result<()>>,
    },
    VisibleChannelIds {
        ids: Vec<u64>,
        resp: oneshot::Sender<Result<std::collections::HashSet<u64>>>,
    },
    GetChannelById {
        channel_id: u64,
        resp: oneshot::Sender<Result<Option<StoredChannel>>>,
    },
    ListChannels {
        limit: usize,
        offset: usize,
        resp: oneshot::Sender<Result<Vec<StoredChannel>>>,
    },
    /// 定向补齐的**完成判据**：目标 user 是否已经能算出显示名。
    HasDisplayableUser {
        user_id: u64,
        resp: oneshot::Sender<Result<bool>>,
    },
    /// 反查依赖：这个 user 的实体变化会影响哪些 DM 会话的投影。
    DmChannelsForPeer {
        peer_user_id: u64,
        resp: oneshot::Sender<Result<Vec<u64>>>,
    },
    /// 会话列表里标题尚未就绪的 DM 对端（本地缺 user 实体）。
    UnresolvedDmPeers {
        limit: usize,
        resp: oneshot::Sender<Result<Vec<u64>>>,
    },
    ListChannelIdentifiersAfter {
        after_channel_id: u64,
        after_channel_type: i32,
        limit: usize,
        resp: oneshot::Sender<Result<Vec<(u64, i32)>>>,
    },
    UpsertChannelExtra {
        input: UpsertChannelExtraInput,
        resp: oneshot::Sender<Result<()>>,
    },
    GetChannelExtra {
        channel_id: u64,
        channel_type: i32,
        resp: oneshot::Sender<Result<Option<StoredChannelExtra>>>,
    },
    MarkMessageSent {
        message_id: u64,
        server_message_id: u64,
        message_seq: u32,
        resp: oneshot::Sender<Result<()>>,
    },
    CreateLocalMessageQueued {
        input: NewMessage,
        local_message_id: u64,
        command_type: String,
        payload: Vec<u8>,
        route_key: Option<String>,
        resp: oneshot::Sender<Result<u64>>,
    },
    OutboxEnqueue {
        local_message_id: u64,
        command_type: String,
        channel_id: u64,
        payload: Vec<u8>,
        route_key: Option<String>,
        resp: oneshot::Sender<Result<()>>,
    },
    OutboxPeek {
        command_type: String,
        limit: usize,
        now_ms: i64,
        resp: oneshot::Sender<Result<Vec<(u64, String, u64, Vec<u8>, Option<String>, i64)>>>,
    },
    OutboxAckSent {
        local_message_id: u64,
        server_message_id: u64,
        message_seq: u32,
        resp: oneshot::Sender<Result<()>>,
    },
    OutboxBumpRetry {
        local_message_id: u64,
        next_attempt_at: i64,
        last_error: String,
        resp: oneshot::Sender<Result<()>>,
    },
    OutboxDrop {
        local_message_id: u64,
        resp: oneshot::Sender<Result<()>>,
    },
    OutboxReject {
        local_message_id: u64,
        status: i64,
        resp: oneshot::Sender<Result<()>>,
    },
    OutboxReconcileSent {
        local_message_id: u64,
        server_message_id: u64,
        resp: oneshot::Sender<Result<()>>,
    },
    UpdateLocalMessageId {
        message_id: u64,
        local_message_id: u64,
        resp: oneshot::Sender<Result<()>>,
    },
    UpdateMessageContent {
        message_id: u64,
        content: String,
        resp: oneshot::Sender<Result<()>>,
    },
    GetLocalMessageId {
        message_id: u64,
        resp: oneshot::Sender<Result<Option<u64>>>,
    },
    GetMessageIdByServerMessageId {
        channel_id: u64,
        channel_type: i32,
        server_message_id: u64,
        resp: oneshot::Sender<Result<Option<u64>>>,
    },
    UpdateMessageStatus {
        message_id: u64,
        status: i32,
        resp: oneshot::Sender<Result<()>>,
    },
    UpdateThumbStatus {
        message_id: u64,
        thumb_status: i32,
        resp: oneshot::Sender<Result<()>>,
    },
    /// 带账号归属的缩略图状态更新。`owner_uid` 与当前 active uid 不一致时**整条放弃**。
    ///
    /// 普通的 [`StorageCmd::UpdateThumbStatus`] 在**执行时**才用 `load_current_uid()`
    /// 解析账号，而缩略图下载是异步的：切号之后完成的那些，会拿旧账号的
    /// message_id 去写新账号的库。返回 `true` = 真的写了。
    UpdateThumbStatusScoped {
        owner_uid: String,
        message_id: u64,
        thumb_status: i32,
        resp: oneshot::Sender<Result<bool>>,
    },
    UpdateMediaDownloaded {
        message_id: u64,
        downloaded: bool,
        resp: oneshot::Sender<Result<()>>,
    },
    FinalizeAttachmentAndEnqueue {
        message_id: u64,
        content: String,
        thumb_status: i32,
        route_key: String,
        payload: Vec<u8>,
        resp: oneshot::Sender<Result<(u64, i32)>>,
    },
    FinalizeLocalAttachment {
        message_id: u64,
        content: String,
        thumb_status: i32,
        resp: oneshot::Sender<Result<(u64, i32)>>,
    },
    SetMessageRevoke {
        message_id: u64,
        revoked: bool,
        revoker: Option<u64>,
        resp: oneshot::Sender<Result<()>>,
    },
    DeleteMessageLocal {
        message_id: u64,
        resp: oneshot::Sender<Result<Option<StoredMessage>>>,
    },
    SetChannelHidden {
        channel_id: u64,
        hidden: bool,
        resp: oneshot::Sender<Result<bool>>,
    },
    DeleteChannelLocal {
        channel_id: u64,
        resp: oneshot::Sender<Result<Vec<StoredMessage>>>,
    },
    SetMessageRevokeByServerMessageId {
        server_message_id: u64,
        revoked: bool,
        revoker: Option<u64>,
        resp: oneshot::Sender<Result<Option<StoredMessage>>>,
    },
    EditMessage {
        message_id: u64,
        content: String,
        edited_at: i32,
        resp: oneshot::Sender<Result<()>>,
    },
    SetMessagePinned {
        message_id: u64,
        is_pinned: bool,
        resp: oneshot::Sender<Result<()>>,
    },
    GetMessageExtra {
        message_id: u64,
        resp: oneshot::Sender<Result<Option<StoredMessageExtra>>>,
    },
    ProjectReadPage {
        rows: Vec<(u64, i32, u64)>,
        resp: oneshot::Sender<Result<()>>,
    },
    ProjectChannelReadCursor {
        channel_id: u64,
        channel_type: i32,
        last_read_pts: u64,
        resp: oneshot::Sender<Result<()>>,
    },
    MarkDeliveryBatch {
        rows: Vec<(u64, u64)>,
        resp: oneshot::Sender<Result<Vec<Option<u64>>>>,
    },
    SavePeerReadPts {
        channel_id: u64,
        channel_type: i32,
        peer_read_pts: u64,
        resp: oneshot::Sender<Result<()>>,
    },
    GetPeerReadPts {
        channel_id: u64,
        channel_type: i32,
        resp: oneshot::Sender<Result<Option<u64>>>,
    },
    GetChannelUnreadCount {
        channel_id: u64,
        channel_type: i32,
        resp: oneshot::Sender<Result<i32>>,
    },
    CountMaterializedUnread {
        channel_id: u64,
        channel_type: i32,
        resp: oneshot::Sender<Result<i32>>,
    },
    GetTotalUnreadCount {
        exclude_muted: bool,
        resp: oneshot::Sender<Result<i32>>,
    },
    UpsertUser {
        input: UpsertUserInput,
        resp: oneshot::Sender<Result<()>>,
    },
    BatchUpsertUsers {
        inputs: Vec<UpsertUserInput>,
        resp: oneshot::Sender<Result<()>>,
    },
    GetUserAvatarCacheScoped {
        owner_uid: String,
        user_id: u64,
        resp: oneshot::Sender<Result<Option<UserAvatarCacheRow>>>,
    },
    SetUserAvatarCacheScoped {
        owner_uid: String,
        user_id: u64,
        url: String,
        local_path: String,
        resp: oneshot::Sender<Result<bool>>,
    },
    ForceSetUserAvatarCache {
        user_id: u64,
        url: String,
        local_path: String,
        resp: oneshot::Sender<Result<bool>>,
    },
    UpdateUserAlias {
        user_id: u64,
        alias: Option<String>,
        resp: oneshot::Sender<Result<()>>,
    },
    GetUserById {
        queued: std::time::Instant,
        user_id: u64,
        resp: oneshot::Sender<Result<Option<StoredUser>>>,
    },
    ListUsersByIds {
        user_ids: Vec<u64>,
        resp: oneshot::Sender<Result<Vec<StoredUser>>>,
    },
    UpsertFriend {
        input: UpsertFriendInput,
        resp: oneshot::Sender<Result<()>>,
    },
    DeleteFriend {
        user_id: u64,
        resp: oneshot::Sender<Result<()>>,
    },
    ListFriends {
        limit: usize,
        offset: usize,
        resp: oneshot::Sender<Result<Vec<StoredFriend>>>,
    },
    ListFriendRequests {
        outgoing: bool,
        statuses: Vec<i16>,
        limit: usize,
        offset: usize,
        resp: oneshot::Sender<Result<Vec<StoredFriend>>>,
    },
    UpsertBlacklistEntry {
        input: UpsertBlacklistInput,
        resp: oneshot::Sender<Result<()>>,
    },
    DeleteBlacklistEntry {
        blocked_user_id: u64,
        resp: oneshot::Sender<Result<()>>,
    },
    ListBlacklistEntries {
        limit: usize,
        offset: usize,
        resp: oneshot::Sender<Result<Vec<StoredBlacklistEntry>>>,
    },
    UpsertGroup {
        input: UpsertGroupInput,
        resp: oneshot::Sender<Result<()>>,
    },
    UpsertGroupBatch {
        input: Vec<UpsertGroupInput>,
        resp: oneshot::Sender<Result<()>>,
    },
    GetGroupById {
        group_id: u64,
        resp: oneshot::Sender<Result<Option<StoredGroup>>>,
    },
    ListGroups {
        limit: usize,
        offset: usize,
        resp: oneshot::Sender<Result<Vec<StoredGroup>>>,
    },
    ApplyMemberBatch {
        changes: Vec<crate::local_store::MemberChange>,
        resp: oneshot::Sender<Result<()>>,
    },
    UpsertGroupMember {
        input: UpsertGroupMemberInput,
        resp: oneshot::Sender<Result<()>>,
    },
    DeleteGroupMember {
        group_id: u64,
        user_id: u64,
        resp: oneshot::Sender<Result<()>>,
    },
    ListGroupMembers {
        group_id: u64,
        limit: usize,
        offset: usize,
        resp: oneshot::Sender<Result<Vec<StoredGroupMember>>>,
    },
    UpsertChannelMember {
        input: UpsertChannelMemberInput,
        resp: oneshot::Sender<Result<()>>,
    },
    ListChannelMembers {
        channel_id: u64,
        channel_type: i32,
        limit: usize,
        offset: usize,
        resp: oneshot::Sender<Result<Vec<StoredChannelMember>>>,
    },
    DeleteChannelMember {
        channel_id: u64,
        channel_type: i32,
        member_uid: u64,
        resp: oneshot::Sender<Result<()>>,
    },
    UpsertMessageReaction {
        input: UpsertMessageReactionInput,
        resp: oneshot::Sender<Result<()>>,
    },
    ListMessageReactions {
        message_id: u64,
        limit: usize,
        offset: usize,
        resp: oneshot::Sender<Result<Vec<StoredMessageReaction>>>,
    },
    RecordMention {
        input: MentionInput,
        resp: oneshot::Sender<Result<u64>>,
    },
    GetUnreadMentionCount {
        channel_id: u64,
        channel_type: i32,
        user_id: u64,
        resp: oneshot::Sender<Result<i32>>,
    },
    ListUnreadMentionMessageIds {
        channel_id: u64,
        channel_type: i32,
        user_id: u64,
        limit: usize,
        resp: oneshot::Sender<Result<Vec<u64>>>,
    },
    MarkMentionRead {
        message_id: u64,
        user_id: u64,
        resp: oneshot::Sender<Result<()>>,
    },
    MarkAllMentionsRead {
        channel_id: u64,
        channel_type: i32,
        user_id: u64,
        resp: oneshot::Sender<Result<()>>,
    },
    GetAllUnreadMentionCounts {
        user_id: u64,
        resp: oneshot::Sender<Result<Vec<UnreadMentionCount>>>,
    },
    UpsertReminder {
        input: UpsertReminderInput,
        resp: oneshot::Sender<Result<()>>,
    },
    ListPendingReminders {
        reminder_uid: u64,
        limit: usize,
        offset: usize,
        resp: oneshot::Sender<Result<Vec<StoredReminder>>>,
    },
    MarkReminderDone {
        reminder_id: u64,
        done: bool,
        resp: oneshot::Sender<Result<()>>,
    },
    PutPendingTimelineMutation {
        mutation: PendingTimelineMutation,
        resp: oneshot::Sender<Result<()>>,
    },
    ListPendingTimelineMutations {
        channel_id: u64,
        channel_type: i32,
        target_server_message_id: u64,
        resp: oneshot::Sender<Result<Vec<PendingTimelineMutation>>>,
    },
    DeletePendingTimelineMutation {
        mutation: PendingTimelineMutation,
        resp: oneshot::Sender<Result<()>>,
    },
    KvPut {
        key: String,
        value: Vec<u8>,
        resp: oneshot::Sender<Result<()>>,
    },
    ClearBootstrapBadges {
        page: Vec<crate::AntiEntropyObservation>,
        resp: oneshot::Sender<Result<Vec<(u64, i32)>>>,
    },
    ObservePage {
        page: Vec<crate::AntiEntropyObservation>, cached: bool, budget: usize,
        resp: oneshot::Sender<Result<Vec<crate::AntiEntropyObservation>>>,
    },
    ReadLocalChannels {
        keys: Vec<(u64, i32)>,
        limit: usize,
        resp: oneshot::Sender<Result<Vec<crate::LocalChannelRead>>>,
    },
    ChannelSnapshot {
        id: u64, kind: i32,
        resp: oneshot::Sender<Result<crate::ChannelSyncSnapshot>>,
    },
    DifferenceUnread {
        id: u64, kind: i32, checkpoint: Option<u64>,
        resp: oneshot::Sender<Result<Option<(StoredChannel, i32)>>>,
    },
    KvGet {
        key: String,
        resp: oneshot::Sender<Result<Option<Vec<u8>>>>,
    },
    KvDelete {
        key: String,
        resp: oneshot::Sender<Result<()>>,
    },
    GetStoragePaths {
        resp: oneshot::Sender<Result<StoragePaths>>,
    },
    GetStoragePathsForUid {
        uid: String,
        resp: oneshot::Sender<Result<StoragePaths>>,
    },
    Shutdown(Option<oneshot::Sender<()>>),
}

#[derive(Clone)]
pub struct StorageHandle {
    tx: mpsc::Sender<StorageCmd>,
}

impl StorageHandle {
    pub(crate) async fn read_scoped<T: Send + 'static>(
        &self,
        owner_uid: String,
        read: impl FnOnce(&LocalStore, &str) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::LocalRead(Box::new(move |store| {
                let result = match store.load_current_uid() {
                    Ok(Some(uid)) if uid == owner_uid => read(store, &uid),
                    Ok(_) => Err(Error::InvalidState("local reader account changed".into())),
                    Err(e) => Err(e),
                };
                let _ = tx.send(result);
            })))
            .map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }
    pub fn start() -> Result<Self> {
        let store = LocalStore::open_default()?;
        let (tx, rx) = mpsc::channel::<StorageCmd>();
        thread::Builder::new()
            .name("privchat-db-actor".to_string())
            .spawn(move || run_loop(store, rx))
            .map_err(|e| Error::Storage(format!("spawn db actor: {e}")))?;
        Ok(Self { tx })
    }

    pub fn start_at(base_dir: std::path::PathBuf) -> Result<Self> {
        let store = LocalStore::open_at(base_dir)?;
        let (tx, rx) = mpsc::channel::<StorageCmd>();
        thread::Builder::new()
            .name("privchat-db-actor".to_string())
            .spawn(move || run_loop(store, rx))
            .map_err(|e| Error::Storage(format!("spawn db actor: {e}")))?;
        Ok(Self { tx })
    }

    pub async fn save_login(&self, uid: String, login: LoginResult) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::SaveLogin {
                uid,
                login,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn set_bootstrap_completed(&self, uid: String, completed: bool) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::SetBootstrapCompleted {
                uid,
                completed,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn load_session(&self, uid: String) -> Result<Option<SessionSnapshot>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::LoadSession { uid, resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn clear_session(&self, uid: String) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ClearSession { uid, resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// bootstrap 水位的独立读法：不要求凭证还在（退出登录后仍读得到）。
    pub async fn load_bootstrap_completed(&self, uid: String) -> Result<bool> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::LoadBootstrapCompleted { uid, resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn commit_authenticated(
        &self,
        user_id: u64,
        access_token: String,
        device_id: String,
    ) -> Result<bool> {
        let (resp, rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::CommitAuthenticated {
                user_id,
                access_token,
                device_id,
                resp,
            })
            .map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn load_access_token(&self, uid: String) -> Result<Option<String>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::LoadAccessToken { uid, resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn load_current_uid(&self) -> Result<Option<String>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::LoadCurrentUid { resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn save_current_uid(&self, uid: String) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::SaveCurrentUid { uid, resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn save_account_display_name(
        &self,
        uid: String,
        display_name: Option<String>,
        username: Option<String>,
        login_mode: Option<String>,
        login_identifier: Option<String>,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::SaveAccountDisplayName {
                uid,
                display_name,
                username,
                login_mode,
                login_identifier,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn clear_current_uid(&self) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ClearCurrentUid { resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn wipe_user_full(&self, uid: String) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::WipeUserFull { uid, resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_local_accounts(&self) -> Result<(Option<String>, Vec<LocalAccountEntry>)> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListLocalAccounts {
                queued: std::time::Instant::now(),
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn create_local_message(
        &self,
        local_message_id: u64,
        input: NewMessage,
    ) -> Result<u64> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::CreateLocalMessage {
                local_message_id,
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_message_by_id(&self, message_id: u64) -> Result<Option<StoredMessage>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetMessageById {
                message_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub(crate) async fn apply_timeline_batch(
        &self,
        rows: Vec<(UpsertRemoteMessageInput, bool)>,
        receipts: Vec<(u64, u64)>,
    ) -> Result<TimelineResult> {
        let (resp, rx) = oneshot::channel();
        self.tx.send(StorageCmd::ApplyTimelineBatch { rows, receipts, resp })
            .map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn upsert_remote_message_with_result(
        &self,
        input: UpsertRemoteMessageInput,
    ) -> Result<UpsertRemoteMessageResult> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertRemoteMessageWithResult {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// Batch upsert remote messages in a single SQLite transaction.
    /// Returns a Vec of results, one per input, in the same order.
    pub async fn batch_upsert_remote_messages(
        &self,
        inputs: Vec<UpsertRemoteMessageInput>,
    ) -> Result<Vec<Result<UpsertRemoteMessageResult>>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::BatchUpsertRemoteMessages {
                inputs,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)
    }

    pub async fn list_messages(
        &self,
        channel_id: u64,
        channel_type: i32,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredMessage>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListMessages {
                channel_id,
                channel_type,
                limit,
                offset,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn max_message_pts(&self, channel_id: u64, channel_type: i32) -> Result<u64> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::MaxMessagePts {
                channel_id,
                channel_type,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn upsert_channel(&self, input: UpsertChannelInput) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertChannel {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }
    pub async fn upsert_channel_batch(&self, input: Vec<UpsertChannelInput>) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertChannelBatch {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub(crate) async fn visible_channel_ids(&self, ids: Vec<u64>) -> Result<std::collections::HashSet<u64>> {
        let (resp, rx) = oneshot::channel();
        self.tx.send(StorageCmd::VisibleChannelIds { ids, resp })
            .map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_channel_by_id(&self, channel_id: u64) -> Result<Option<StoredChannel>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetChannelById {
                channel_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn has_displayable_user(&self, user_id: u64) -> Result<bool> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::HasDisplayableUser {
                user_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn dm_channels_for_peer(&self, peer_user_id: u64) -> Result<Vec<u64>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::DmChannelsForPeer {
                peer_user_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn unresolved_dm_peers(&self, limit: usize) -> Result<Vec<u64>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UnresolvedDmPeers {
                limit,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_channels(&self, limit: usize, offset: usize) -> Result<Vec<StoredChannel>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListChannels {
                limit,
                offset,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_channel_identifiers_after(
        &self,
        after_channel_id: u64,
        after_channel_type: i32,
        limit: usize,
    ) -> Result<Vec<(u64, i32)>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListChannelIdentifiersAfter {
                after_channel_id,
                after_channel_type,
                limit,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn upsert_channel_extra(&self, input: UpsertChannelExtraInput) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertChannelExtra {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_channel_extra(
        &self,
        channel_id: u64,
        channel_type: i32,
    ) -> Result<Option<StoredChannelExtra>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetChannelExtra {
                channel_id,
                channel_type,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn mark_message_sent(
        &self,
        message_id: u64,
        server_message_id: u64,
        message_seq: u32,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::MarkMessageSent {
                message_id,
                server_message_id,
                message_seq,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// 建消息 + 入队命令，同一事务。避免「幽灵消息」：UI 有、命令没有。
    pub async fn create_local_message_queued(
        &self,
        input: NewMessage,
        local_message_id: u64,
        command_type: &str,
        payload: Vec<u8>,
        route_key: Option<String>,
    ) -> Result<u64> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::CreateLocalMessageQueued {
                input,
                local_message_id,
                command_type: command_type.to_string(),
                payload,
                route_key,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// 入队出站命令（置发送中 + 写 outbox，同一事务）。MESSAGE_SPEC §8.3。
    pub async fn outbox_enqueue(
        &self,
        local_message_id: u64,
        command_type: &str,
        channel_id: u64,
        payload: Vec<u8>,
        route_key: Option<String>,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::OutboxEnqueue {
                local_message_id,
                command_type: command_type.to_string(),
                channel_id,
                payload,
                route_key,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// `(local_message_id, command_type, channel_id, payload, route_key, retry_count)`
    pub async fn outbox_peek(
        &self,
        command_type: &str,
        limit: usize,
        now_ms: i64,
    ) -> Result<Vec<(u64, String, u64, Vec<u8>, Option<String>, i64)>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::OutboxPeek {
                command_type: command_type.to_string(),
                limit,
                now_ms,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// 确认送达：更新消息 + 删除 outbox 行，同一事务。失败即整体回滚。
    pub async fn outbox_ack_sent(
        &self,
        local_message_id: u64,
        server_message_id: u64,
        message_seq: u32,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::OutboxAckSent {
                local_message_id,
                server_message_id,
                message_seq,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn outbox_bump_retry(
        &self,
        local_message_id: u64,
        next_attempt_at: i64,
        last_error: &str,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::OutboxBumpRetry {
                local_message_id,
                next_attempt_at,
                last_error: last_error.to_string(),
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn outbox_drop(&self, local_message_id: u64) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::OutboxDrop {
                local_message_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// 服务端拒绝：标记消息失败 + 删除命令，同一事务。
    pub async fn outbox_reject(&self, local_message_id: u64, status: i64) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::OutboxReject {
                local_message_id,
                status,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// 自推送对账：补记已送达 + 删除命令，同一事务。
    pub async fn outbox_reconcile_sent(
        &self,
        local_message_id: u64,
        server_message_id: u64,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::OutboxReconcileSent {
                local_message_id,
                server_message_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn update_message_content(&self, message_id: u64, content: &str) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpdateMessageContent {
                message_id,
                content: content.to_string(),
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn update_local_message_id(
        &self,
        message_id: u64,
        local_message_id: u64,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpdateLocalMessageId {
                message_id,
                local_message_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_local_message_id(&self, message_id: u64) -> Result<Option<u64>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetLocalMessageId {
                message_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_message_id_by_server_message_id(
        &self,
        channel_id: u64,
        channel_type: i32,
        server_message_id: u64,
    ) -> Result<Option<u64>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetMessageIdByServerMessageId {
                channel_id,
                channel_type,
                server_message_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn update_message_status(&self, message_id: u64, status: i32) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpdateMessageStatus {
                message_id,
                status,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn update_thumb_status(&self, message_id: u64, thumb_status: i32) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpdateThumbStatus {
                message_id,
                thumb_status,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// 见 [`StorageCmd::UpdateThumbStatusScoped`]。返回 `false` = 账号已切换，未写入。
    pub async fn update_thumb_status_scoped(
        &self,
        owner_uid: String,
        message_id: u64,
        thumb_status: i32,
    ) -> Result<bool> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpdateThumbStatusScoped {
                owner_uid,
                message_id,
                thumb_status,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn update_media_downloaded(&self, message_id: u64, downloaded: bool) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpdateMediaDownloaded {
                message_id,
                downloaded,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn finalize_local_attachment(
        &self,
        message_id: u64,
        content: String,
        thumb_status: i32,
    ) -> Result<(u64, i32)> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::FinalizeLocalAttachment {
                message_id,
                content,
                thumb_status,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// 附件定稿 + 入队命令，同一事务。见 `LocalStore::finalize_attachment_and_enqueue`。
    pub async fn finalize_attachment_and_enqueue(
        &self,
        message_id: u64,
        content: String,
        thumb_status: i32,
        route_key: String,
        payload: Vec<u8>,
    ) -> Result<(u64, i32)> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::FinalizeAttachmentAndEnqueue {
                message_id,
                content,
                thumb_status,
                route_key,
                payload,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn set_message_revoke(
        &self,
        message_id: u64,
        revoked: bool,
        revoker: Option<u64>,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::SetMessageRevoke {
                message_id,
                revoked,
                revoker,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn delete_message_local(&self, message_id: u64) -> Result<Option<StoredMessage>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::DeleteMessageLocal {
                message_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn set_channel_hidden(&self, channel_id: u64, hidden: bool) -> Result<bool> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::SetChannelHidden {
                channel_id,
                hidden,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn delete_channel_local(&self, channel_id: u64) -> Result<Vec<StoredMessage>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::DeleteChannelLocal {
                channel_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn set_message_revoke_by_server_message_id(
        &self,
        server_message_id: u64,
        revoked: bool,
        revoker: Option<u64>,
    ) -> Result<Option<StoredMessage>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::SetMessageRevokeByServerMessageId {
                server_message_id,
                revoked,
                revoker,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn edit_message(&self, message_id: u64, content: &str, edited_at: i32) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::EditMessage {
                message_id,
                content: content.to_string(),
                edited_at,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn set_message_pinned(&self, message_id: u64, is_pinned: bool) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::SetMessagePinned {
                message_id,
                is_pinned,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_message_extra(&self, message_id: u64) -> Result<Option<StoredMessageExtra>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetMessageExtra {
                message_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub(crate) async fn project_read_page(&self, rows: Vec<(u64, i32, u64)>) -> Result<()> {
        if rows.is_empty() { return Ok(()); }
        let (resp, rx) = oneshot::channel();
        self.tx.send(StorageCmd::ProjectReadPage { rows, resp }).map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn project_channel_read_cursor(
        &self,
        channel_id: u64,
        channel_type: i32,
        last_read_pts: u64,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ProjectChannelReadCursor {
                channel_id,
                channel_type,
                last_read_pts,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub(crate) async fn mark_delivery_batch(
        &self, rows: Vec<(u64, u64)>,
    ) -> Result<Vec<Option<u64>>> {
        let (resp, rx) = oneshot::channel();
        self.tx.send(StorageCmd::MarkDeliveryBatch { rows, resp })
            .map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn save_peer_read_pts(
        &self,
        channel_id: u64,
        channel_type: i32,
        peer_read_pts: u64,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::SavePeerReadPts {
                channel_id,
                channel_type,
                peer_read_pts,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_peer_read_pts(
        &self,
        channel_id: u64,
        channel_type: i32,
    ) -> Result<Option<u64>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetPeerReadPts {
                channel_id,
                channel_type,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_channel_unread_count(
        &self,
        channel_id: u64,
        channel_type: i32,
    ) -> Result<i32> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetChannelUnreadCount {
                channel_id,
                channel_type,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn count_materialized_unread(
        &self,
        channel_id: u64,
        channel_type: i32,
    ) -> Result<i32> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::CountMaterializedUnread {
                channel_id,
                channel_type,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_total_unread_count(&self, exclude_muted: bool) -> Result<i32> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetTotalUnreadCount {
                exclude_muted,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn upsert_user(&self, input: UpsertUserInput) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertUser {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn batch_upsert_users(&self, inputs: Vec<UpsertUserInput>) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::BatchUpsertUsers {
                inputs,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// AVATAR_CACHE_SPEC P1: 读 user 行头像缓存状态。
    pub async fn get_user_avatar_cache_scoped(
        &self,
        owner_uid: String,
        user_id: u64,
    ) -> Result<Option<UserAvatarCacheRow>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetUserAvatarCacheScoped {
                owner_uid,
                user_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// AVATAR_CACHE_SPEC P1: 下载成功后落库；返回 false = avatar URL 已再变，未写。
    pub async fn set_user_avatar_cache_scoped(
        &self,
        owner_uid: String,
        user_id: u64,
        url: String,
        local_path: String,
    ) -> Result<bool> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::SetUserAvatarCacheScoped {
                owner_uid,
                user_id,
                url,
                local_path,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// 显式 re-cache 强制写（不走 avatar 门控）；见 [`LocalStore::force_set_user_avatar_cache`]。
    pub async fn force_set_user_avatar_cache(
        &self,
        user_id: u64,
        url: String,
        local_path: String,
    ) -> Result<bool> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ForceSetUserAvatarCache {
                user_id,
                url,
                local_path,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn update_user_alias(&self, user_id: u64, alias: Option<String>) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpdateUserAlias {
                user_id,
                alias,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_user_by_id(&self, user_id: u64) -> Result<Option<StoredUser>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetUserById {
                queued: std::time::Instant::now(),
                user_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_users_by_ids(&self, user_ids: Vec<u64>) -> Result<Vec<StoredUser>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListUsersByIds {
                user_ids,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn upsert_friend(&self, input: UpsertFriendInput) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertFriend {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn delete_friend(&self, user_id: u64) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::DeleteFriend {
                user_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_friends(&self, limit: usize, offset: usize) -> Result<Vec<StoredFriend>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListFriends {
                limit,
                offset,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_friend_requests(
        &self,
        outgoing: bool,
        statuses: Vec<i16>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredFriend>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListFriendRequests {
                outgoing,
                statuses,
                limit,
                offset,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn upsert_blacklist_entry(&self, input: UpsertBlacklistInput) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertBlacklistEntry {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn delete_blacklist_entry(&self, blocked_user_id: u64) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::DeleteBlacklistEntry {
                blocked_user_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_blacklist_entries(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredBlacklistEntry>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListBlacklistEntries {
                limit,
                offset,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn upsert_group(&self, input: UpsertGroupInput) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertGroup {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }
    pub async fn upsert_group_batch(&self, input: Vec<UpsertGroupInput>) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertGroupBatch {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_group_by_id(&self, group_id: u64) -> Result<Option<StoredGroup>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetGroupById {
                group_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_groups(&self, limit: usize, offset: usize) -> Result<Vec<StoredGroup>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListGroups {
                limit,
                offset,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub(crate) async fn apply_member_batch(
        &self,
        changes: Vec<crate::local_store::MemberChange>,
    ) -> Result<()> {
        let (resp, rx) = oneshot::channel();
        self.tx.send(StorageCmd::ApplyMemberBatch { changes, resp })
            .map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn upsert_group_member(&self, input: UpsertGroupMemberInput) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertGroupMember {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn upsert_channel_member(&self, input: UpsertChannelMemberInput) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertChannelMember {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_channel_members(
        &self,
        channel_id: u64,
        channel_type: i32,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredChannelMember>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListChannelMembers {
                channel_id,
                channel_type,
                limit,
                offset,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn delete_channel_member(
        &self,
        channel_id: u64,
        channel_type: i32,
        member_uid: u64,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::DeleteChannelMember {
                channel_id,
                channel_type,
                member_uid,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_group_members(
        &self,
        group_id: u64,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredGroupMember>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListGroupMembers {
                group_id,
                limit,
                offset,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn delete_group_member(&self, group_id: u64, user_id: u64) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::DeleteGroupMember {
                group_id,
                user_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn upsert_message_reaction(&self, input: UpsertMessageReactionInput) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertMessageReaction {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_message_reactions(
        &self,
        message_id: u64,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredMessageReaction>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListMessageReactions {
                message_id,
                limit,
                offset,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn record_mention(&self, input: MentionInput) -> Result<u64> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::RecordMention {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_unread_mention_count(
        &self,
        channel_id: u64,
        channel_type: i32,
        user_id: u64,
    ) -> Result<i32> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetUnreadMentionCount {
                channel_id,
                channel_type,
                user_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_unread_mention_message_ids(
        &self,
        channel_id: u64,
        channel_type: i32,
        user_id: u64,
        limit: usize,
    ) -> Result<Vec<u64>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListUnreadMentionMessageIds {
                channel_id,
                channel_type,
                user_id,
                limit,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn mark_mention_read(&self, message_id: u64, user_id: u64) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::MarkMentionRead {
                message_id,
                user_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn mark_all_mentions_read(
        &self,
        channel_id: u64,
        channel_type: i32,
        user_id: u64,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::MarkAllMentionsRead {
                channel_id,
                channel_type,
                user_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_all_unread_mention_counts(
        &self,
        user_id: u64,
    ) -> Result<Vec<UnreadMentionCount>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetAllUnreadMentionCounts {
                user_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn upsert_reminder(&self, input: UpsertReminderInput) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::UpsertReminder {
                input,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_pending_reminders(
        &self,
        reminder_uid: u64,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredReminder>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListPendingReminders {
                reminder_uid,
                limit,
                offset,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn mark_reminder_done(&self, reminder_id: u64, done: bool) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::MarkReminderDone {
                reminder_id,
                done,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn put_pending_timeline_mutation(
        &self,
        mutation: PendingTimelineMutation,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::PutPendingTimelineMutation {
                mutation,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn list_pending_timeline_mutations(
        &self,
        channel_id: u64,
        channel_type: i32,
        target_server_message_id: u64,
    ) -> Result<Vec<PendingTimelineMutation>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::ListPendingTimelineMutations {
                channel_id,
                channel_type,
                target_server_message_id,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn delete_pending_timeline_mutation(
        &self,
        mutation: PendingTimelineMutation,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::DeletePendingTimelineMutation {
                mutation,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn kv_put(&self, key: String, value: Vec<u8>) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::KvPut {
                key,
                value,
                resp: resp_tx,
            })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub(crate) async fn clear_bootstrap_badges(
        &self, page: Vec<crate::AntiEntropyObservation>,
    ) -> Result<Vec<(u64, i32)>> {
        let (resp, rx) = oneshot::channel();
        self.tx.send(StorageCmd::ClearBootstrapBadges { page, resp })
            .map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub(crate) async fn observe_page(&self, page: Vec<crate::AntiEntropyObservation>, cached: bool, budget: usize) -> Result<Vec<crate::AntiEntropyObservation>> {
        let (resp, rx) = oneshot::channel();
        self.tx.send(StorageCmd::ObservePage { page, cached, budget, resp })
            .map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub(crate) async fn read_local_channels(
        &self, keys: Vec<(u64, i32)>, limit: usize,
    ) -> Result<Vec<crate::LocalChannelRead>> {
        crate::validate_local_page(&keys, limit)?;
        let (resp, rx) = oneshot::channel();
        self.tx.send(StorageCmd::ReadLocalChannels { keys, limit, resp })
            .map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub(crate) async fn channel_snapshot(&self, id: u64, kind: i32) -> Result<crate::ChannelSyncSnapshot> {
        let (resp, rx) = oneshot::channel();
        self.tx.send(StorageCmd::ChannelSnapshot { id, kind, resp })
            .map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub(crate) async fn difference_unread(
        &self, id: u64, kind: i32, checkpoint: Option<u64>,
    ) -> Result<Option<(StoredChannel, i32)>> {
        let (resp, rx) = oneshot::channel();
        self.tx.send(StorageCmd::DifferenceUnread { id, kind, checkpoint, resp })
            .map_err(|_| Error::ActorClosed)?;
        rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn kv_get(&self, key: String) -> Result<Option<Vec<u8>>> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::KvGet { key, resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn kv_delete(&self, key: String) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::KvDelete { key, resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub async fn get_storage_paths(&self) -> Result<StoragePaths> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetStoragePaths { resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    /// Resolve storage for the task owner rather than the process-wide active
    /// account. Background work must never ask "who is current now?" after it
    /// has already been scoped to a different account.
    pub async fn get_storage_paths_for_uid(&self, uid: String) -> Result<StoragePaths> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx
            .send(StorageCmd::GetStoragePathsForUid { uid, resp: resp_tx })
            .map_err(|_| Error::ActorClosed)?;
        resp_rx.await.map_err(|_| Error::ActorClosed)?
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(StorageCmd::Shutdown(None));
    }

    pub(crate) async fn shutdown_and_wait(&self) {
        let (done, closed) = oneshot::channel();
        if self.tx.send(StorageCmd::Shutdown(Some(done))).is_ok() {
            let _ = closed.await;
        }
    }
}

/// Flush a batch of UpsertRemoteMessage commands in a single transaction.
fn flush_upsert_batch(
    store: &LocalStore,
    batch: Vec<(
        UpsertRemoteMessageInput,
        oneshot::Sender<Result<UpsertRemoteMessageResult>>,
    )>,
) {
    if batch.is_empty() {
        return;
    }
    match store.load_current_uid() {
        Ok(Some(uid)) => {
            let inputs: Vec<_> = batch.iter().map(|(i, _)| i.clone()).collect();
            let results = store.batch_upsert_remote_messages(&uid, &inputs);
            for ((_, resp), result) in batch.into_iter().zip(results.into_iter()) {
                let _ = resp.send(result);
            }
        }
        Ok(None) => {
            for (_, resp) in batch {
                let _ = resp.send(Err(Error::InvalidState(
                    "current uid is not set".to_string(),
                )));
            }
        }
        Err(e) => {
            for (_, resp) in batch {
                let _ = resp.send(Err(Error::Storage(format!("load uid: {e}"))));
            }
        }
    }
}

fn handle_single_cmd(store: &LocalStore, cmd: StorageCmd) {
    // Helper macro to reduce boilerplate for commands that need current uid
    macro_rules! with_uid {
        ($resp:expr, |$uid:ident| $body:expr) => {
            let result = match store.load_current_uid() {
                Ok(Some($uid)) => $body,
                Ok(None) => Err(Error::InvalidState("current uid is not set".to_string())),
                Err(e) => Err(e),
            };
            let _ = $resp.send(result);
        };
    }

    match cmd {
        StorageCmd::LocalRead(read) => read(store),
        StorageCmd::SaveLogin { uid, login, resp } => {
            let result = store.save_login(&uid, &login).and_then(|_| store.flush_user(&uid));
            let _ = resp.send(result);
        }
        StorageCmd::SetBootstrapCompleted {
            uid,
            completed,
            resp,
        } => {
            let _ = resp.send(store.set_bootstrap_completed(&uid, completed));
        }
        StorageCmd::LoadSession { uid, resp } => {
            let _ = resp.send(store.load_session(&uid));
        }
        StorageCmd::ClearSession { uid, resp } => {
            let _ = resp.send(store.clear_session(&uid));
        }
        StorageCmd::LoadBootstrapCompleted { uid, resp } => {
            let _ = resp.send(store.load_bootstrap_completed(&uid));
        }
        StorageCmd::CommitAuthenticated {
            user_id,
            access_token,
            device_id,
            resp,
        } => {
            let _ = resp.send(store.commit_authenticated(user_id, access_token, device_id));
        }
        StorageCmd::LoadAccessToken { uid, resp } => {
            let _ = resp.send(store.load_access_token(&uid));
        }
        StorageCmd::LoadCurrentUid { resp } => {
            let _ = resp.send(store.load_current_uid());
        }
        StorageCmd::SaveCurrentUid { uid, resp } => {
            let _ = resp.send(store.save_current_uid(&uid));
        }
        StorageCmd::SaveAccountDisplayName {
            uid,
            display_name,
            username,
            login_mode,
            login_identifier,
            resp,
        } => {
            let _ = resp.send(store.save_account_display_name(
                &uid,
                display_name.as_deref(),
                username.as_deref(),
                login_mode.as_deref(),
                login_identifier.as_deref(),
            ));
        }
        StorageCmd::ClearCurrentUid { resp } => {
            let _ = resp.send(store.clear_current_uid());
        }
        StorageCmd::WipeUserFull { uid, resp } => {
            let _ = resp.send(store.wipe_user_full(&uid));
        }
        StorageCmd::ListLocalAccounts { resp, queued } => {
            let start = std::time::Instant::now();
            let result = store.list_local_accounts();
            if crate::actor_logs_enabled() {
                eprintln!("[SDK.storage.ListLocalAccounts] queue_us={} read_us={}",
                    (start - queued).as_micros(), start.elapsed().as_micros());
            }
            let _ = resp.send(result);
        }
        StorageCmd::CreateLocalMessage {
            local_message_id,
            input,
            resp,
        } => {
            with_uid!(resp, |uid| store.create_local_message(
                &uid,
                &input,
                local_message_id
            ));
        }
        StorageCmd::GetMessageById { message_id, resp } => {
            with_uid!(resp, |uid| store.get_message_by_id(&uid, message_id));
        }
        StorageCmd::ApplyTimelineBatch { rows, receipts, resp } => {
            with_uid!(resp, |uid| store.apply_timeline_with_receipts(&uid, &rows, &receipts)
                .or_else(|err| {
                    // Rollback released the account connection. Isolate a bad receipt
                    // and let the caller retry the suffix through its normal path.
                    if receipts.is_empty() { return Err(err); }
                    store.apply_timeline_batch(&uid, &rows).map(|v| (v, Vec::new()))
                })
                .map(|(applied, delivered)| {
                    (rows.into_iter().map(|(input, _)| input).zip(applied).collect(), delivered)
                }));
        }
        StorageCmd::UpsertRemoteMessageWithResult { input, resp } => {
            with_uid!(resp, |uid| store
                .upsert_remote_message_with_result(&uid, &input));
        }
        StorageCmd::BatchUpsertRemoteMessages { inputs, resp } => {
            let result = match store.load_current_uid() {
                Ok(Some(uid)) => store.batch_upsert_remote_messages(&uid, &inputs),
                Ok(None) => inputs
                    .iter()
                    .map(|_| Err(Error::InvalidState("current uid is not set".to_string())))
                    .collect(),
                Err(e) => inputs
                    .iter()
                    .map(|_| Err(Error::Storage(format!("load uid: {e}"))))
                    .collect(),
            };
            let _ = resp.send(result);
        }
        StorageCmd::ListMessages {
            channel_id,
            channel_type,
            limit,
            offset,
            resp,
        } => {
            with_uid!(resp, |uid| store.list_messages(
                &uid,
                channel_id,
                channel_type,
                limit,
                offset
            ));
        }
        StorageCmd::MaxMessagePts {
            channel_id,
            channel_type,
            resp,
        } => {
            with_uid!(resp, |uid| store.max_message_pts(
                &uid,
                channel_id,
                channel_type
            ));
        }
        StorageCmd::UpsertChannel { input, resp } => {
            with_uid!(resp, |uid| store.upsert_channel(&uid, &input));
        }
        StorageCmd::UpsertChannelBatch { input, resp } => {
            with_uid!(resp, |uid| store.upsert_channel_batch(&uid, &input));
        }
        StorageCmd::VisibleChannelIds { ids, resp } => {
            with_uid!(resp, |uid| store.visible_channel_ids(&uid, &ids));
        }
        StorageCmd::GetChannelById { channel_id, resp } => {
            with_uid!(resp, |uid| store.get_channel_by_id(&uid, channel_id));
        }
        StorageCmd::HasDisplayableUser { user_id, resp } => {
            with_uid!(resp, |uid| store.has_displayable_user(&uid, user_id));
        }
        StorageCmd::DmChannelsForPeer { peer_user_id, resp } => {
            with_uid!(resp, |uid| store.dm_channels_for_peer(&uid, peer_user_id));
        }
        StorageCmd::UnresolvedDmPeers { limit, resp } => {
            with_uid!(resp, |uid| store.unresolved_dm_peers(&uid, limit));
        }
        StorageCmd::ListChannels {
            limit,
            offset,
            resp,
        } => {
            with_uid!(resp, |uid| store.list_channels(&uid, limit, offset));
        }
        StorageCmd::UpsertChannelExtra { input, resp } => {
            with_uid!(resp, |uid| store.upsert_channel_extra(&uid, &input));
        }
        StorageCmd::GetChannelExtra {
            channel_id,
            channel_type,
            resp,
        } => {
            with_uid!(resp, |uid| store.get_channel_extra(
                &uid,
                channel_id,
                channel_type
            ));
        }
        StorageCmd::ListChannelIdentifiersAfter {
            after_channel_id,
            after_channel_type,
            limit,
            resp,
        } => {
            with_uid!(resp, |uid| store.list_channel_identifiers_after(
                &uid,
                after_channel_id,
                after_channel_type,
                limit
            ));
        }
        StorageCmd::MarkMessageSent {
            message_id,
            server_message_id,
            message_seq,
            resp,
        } => {
            with_uid!(resp, |uid| store.mark_message_sent(
                &uid,
                message_id,
                server_message_id,
                message_seq
            ));
        }
        StorageCmd::CreateLocalMessageQueued {
            input,
            local_message_id,
            command_type,
            payload,
            route_key,
            resp,
        } => {
            with_uid!(resp, |uid| store.create_local_message_queued(
                &uid,
                &input,
                local_message_id,
                &command_type,
                &payload,
                route_key.as_deref()
            ));
        }
        StorageCmd::OutboxEnqueue {
            local_message_id,
            command_type,
            channel_id,
            payload,
            route_key,
            resp,
        } => {
            with_uid!(resp, |uid| store.outbox_enqueue(
                &uid,
                local_message_id,
                &command_type,
                channel_id,
                &payload,
                route_key.as_deref()
            ));
        }
        StorageCmd::OutboxPeek {
            command_type,
            limit,
            now_ms,
            resp,
        } => {
            with_uid!(resp, |uid| store.outbox_peek(
                &uid,
                &command_type,
                limit,
                now_ms
            ));
        }
        StorageCmd::OutboxAckSent {
            local_message_id,
            server_message_id,
            message_seq,
            resp,
        } => {
            with_uid!(resp, |uid| store.outbox_ack_sent(
                &uid,
                local_message_id,
                server_message_id,
                message_seq
            ));
        }
        StorageCmd::OutboxBumpRetry {
            local_message_id,
            next_attempt_at,
            last_error,
            resp,
        } => {
            with_uid!(resp, |uid| store.outbox_bump_retry(
                &uid,
                local_message_id,
                next_attempt_at,
                &last_error
            ));
        }
        StorageCmd::OutboxDrop {
            local_message_id,
            resp,
        } => {
            with_uid!(resp, |uid| store.outbox_drop(&uid, local_message_id));
        }
        StorageCmd::OutboxReject {
            local_message_id,
            status,
            resp,
        } => {
            with_uid!(resp, |uid| store.outbox_reject(
                &uid,
                local_message_id,
                status
            ));
        }
        StorageCmd::OutboxReconcileSent {
            local_message_id,
            server_message_id,
            resp,
        } => {
            with_uid!(resp, |uid| store.outbox_reconcile_sent(
                &uid,
                local_message_id,
                server_message_id
            ));
        }
        StorageCmd::UpdateLocalMessageId {
            message_id,
            local_message_id,
            resp,
        } => {
            with_uid!(resp, |uid| store.update_local_message_id(
                &uid,
                message_id,
                local_message_id
            ));
        }
        StorageCmd::UpdateMessageContent {
            message_id,
            content,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .update_message_content_local(&uid, message_id, &content));
        }
        StorageCmd::GetLocalMessageId { message_id, resp } => {
            with_uid!(resp, |uid| store.get_local_message_id(&uid, message_id));
        }
        StorageCmd::GetMessageIdByServerMessageId {
            channel_id,
            channel_type,
            server_message_id,
            resp,
        } => {
            with_uid!(resp, |uid| store.get_message_id_by_server_message_id(
                &uid,
                channel_id,
                channel_type,
                server_message_id
            ));
        }
        StorageCmd::UpdateMessageStatus {
            message_id,
            status,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .update_message_status(&uid, message_id, status));
        }
        StorageCmd::UpdateThumbStatusScoped {
            owner_uid,
            message_id,
            thumb_status,
            resp,
        } => {
            // 归属校验和写入在同一个 storage actor 轮次里完成，中间没有 await，
            // 所以不存在「查完 uid、写之前又被切走」的窗口。
            let result = match store.load_current_uid() {
                // 账号对上**且**真的改到了一行才算成功。零行说明这条消息在本地不存在
                // （被清理/从未落库），此时发 `thumbnail_ready` 是在骗 UI。
                Ok(Some(uid)) if uid == owner_uid => {
                    store.update_thumb_status(&uid, message_id, thumb_status)
                }
                Ok(_) => Ok(false),
                Err(e) => Err(e),
            };
            let _ = resp.send(result);
        }
        StorageCmd::UpdateThumbStatus {
            message_id,
            thumb_status,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .update_thumb_status(&uid, message_id, thumb_status)
                .map(|_| ()));
        }
        StorageCmd::UpdateMediaDownloaded {
            message_id,
            downloaded,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .update_media_downloaded(&uid, message_id, downloaded));
        }
        StorageCmd::FinalizeAttachmentAndEnqueue {
            message_id,
            content,
            thumb_status,
            route_key,
            payload,
            resp,
        } => {
            with_uid!(resp, |uid| store.finalize_attachment_and_enqueue(
                &uid,
                message_id,
                &content,
                thumb_status,
                &route_key,
                &payload
            ));
        }
        StorageCmd::FinalizeLocalAttachment {
            message_id,
            content,
            thumb_status,
            resp,
        } => {
            with_uid!(resp, |uid| store.finalize_local_attachment(
                &uid,
                message_id,
                &content,
                thumb_status
            ));
        }
        StorageCmd::SetMessageRevoke {
            message_id,
            revoked,
            revoker,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .set_message_revoke(&uid, message_id, revoked, revoker));
        }
        StorageCmd::DeleteMessageLocal { message_id, resp } => {
            with_uid!(resp, |uid| store.delete_message_local(&uid, message_id));
        }
        StorageCmd::SetChannelHidden {
            channel_id,
            hidden,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .set_channel_hidden(&uid, channel_id, hidden));
        }
        StorageCmd::DeleteChannelLocal { channel_id, resp } => {
            with_uid!(resp, |uid| store.delete_channel_local(&uid, channel_id));
        }
        StorageCmd::SetMessageRevokeByServerMessageId {
            server_message_id,
            revoked,
            revoker,
            resp,
        } => {
            with_uid!(resp, |uid| store.set_message_revoke_by_server_message_id(
                &uid,
                server_message_id,
                revoked,
                revoker
            ));
        }
        StorageCmd::EditMessage {
            message_id,
            content,
            edited_at,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .edit_message(&uid, message_id, &content, edited_at));
        }
        StorageCmd::SetMessagePinned {
            message_id,
            is_pinned,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .set_message_pinned(&uid, message_id, is_pinned));
        }
        StorageCmd::GetMessageExtra { message_id, resp } => {
            with_uid!(resp, |uid| store.get_message_extra(&uid, message_id));
        }
        StorageCmd::ProjectReadPage { rows, resp } => {
            with_uid!(resp, |uid| store.project_read_page(&uid, &rows));
        }
        StorageCmd::ProjectChannelReadCursor {
            channel_id,
            channel_type,
            last_read_pts,
            resp,
        } => {
            with_uid!(resp, |uid| store.project_channel_read_cursor(
                &uid,
                channel_id,
                channel_type,
                last_read_pts
            ));
        }
        StorageCmd::MarkDeliveryBatch { rows, resp } => {
            with_uid!(resp, |uid| store.mark_delivery_batch(&uid, &rows));
        }
        StorageCmd::SavePeerReadPts {
            channel_id,
            channel_type,
            peer_read_pts,
            resp,
        } => {
            with_uid!(resp, |uid| store.save_peer_read_pts(
                &uid,
                channel_id,
                channel_type,
                peer_read_pts
            ));
        }
        StorageCmd::GetPeerReadPts {
            channel_id,
            channel_type,
            resp,
        } => {
            with_uid!(resp, |uid| store.get_peer_read_pts(
                &uid,
                channel_id,
                channel_type
            ));
        }
        StorageCmd::GetChannelUnreadCount {
            channel_id,
            channel_type,
            resp,
        } => {
            with_uid!(resp, |uid| store.get_channel_unread_count(
                &uid,
                channel_id,
                channel_type
            ));
        }
        StorageCmd::CountMaterializedUnread {
            channel_id,
            channel_type,
            resp,
        } => {
            with_uid!(resp, |uid| store.count_materialized_unread(
                &uid,
                channel_id,
                channel_type
            ));
        }
        StorageCmd::GetTotalUnreadCount {
            exclude_muted,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .get_total_unread_count(&uid, exclude_muted));
        }
        StorageCmd::UpsertUser { input, resp } => {
            with_uid!(resp, |uid| store.upsert_user(&uid, &input));
        }
        StorageCmd::BatchUpsertUsers { inputs, resp } => {
            with_uid!(resp, |uid| store.batch_upsert_users(&uid, &inputs));
        }
        StorageCmd::GetUserAvatarCacheScoped {
            owner_uid,
            user_id,
            resp,
        } => {
            let result = match store.load_current_uid() {
                Ok(Some(uid)) if uid == owner_uid => store.get_user_avatar_cache(&uid, user_id),
                Ok(_) => Ok(None),
                Err(e) => Err(e),
            };
            let _ = resp.send(result);
        }
        StorageCmd::SetUserAvatarCacheScoped {
            owner_uid,
            user_id,
            url,
            local_path,
            resp,
        } => {
            let result = match store.load_current_uid() {
                Ok(Some(uid)) if uid == owner_uid => {
                    store.set_user_avatar_cache(&uid, user_id, &url, &local_path)
                }
                Ok(_) => Ok(false),
                Err(e) => Err(e),
            };
            let _ = resp.send(result);
        }
        StorageCmd::ForceSetUserAvatarCache {
            user_id,
            url,
            local_path,
            resp,
        } => {
            with_uid!(resp, |uid| store.force_set_user_avatar_cache(
                &uid,
                user_id,
                &url,
                &local_path
            ));
        }
        StorageCmd::UpdateUserAlias {
            user_id,
            alias,
            resp,
        } => {
            with_uid!(resp, |uid| store.update_user_alias(&uid, user_id, alias));
        }
        StorageCmd::GetUserById { user_id, resp, queued } => {
            let start = std::time::Instant::now();
            let result = store.load_current_uid().and_then(|uid| {
                let uid = uid.ok_or_else(|| Error::InvalidState("current uid is not set".to_string()))?;
                store.get_user_by_id(&uid, user_id)
            });
            if crate::actor_logs_enabled() {
                eprintln!("[SDK.storage.GetUserById] queue_us={} read_us={}",
                    (start - queued).as_micros(), start.elapsed().as_micros());
            }
            let _ = resp.send(result);
        }
        StorageCmd::ListUsersByIds { user_ids, resp } => {
            with_uid!(resp, |uid| store.list_users_by_ids(&uid, &user_ids));
        }
        StorageCmd::UpsertFriend { input, resp } => {
            with_uid!(resp, |uid| store.upsert_friend(&uid, &input));
        }
        StorageCmd::DeleteFriend { user_id, resp } => {
            with_uid!(resp, |uid| store.delete_friend(&uid, user_id));
        }
        StorageCmd::ListFriends {
            limit,
            offset,
            resp,
        } => {
            with_uid!(resp, |uid| store.list_friends(&uid, limit, offset));
        }
        StorageCmd::ListFriendRequests {
            outgoing,
            statuses,
            limit,
            offset,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .list_friend_requests(&uid, outgoing, &statuses, limit, offset));
        }
        StorageCmd::UpsertBlacklistEntry { input, resp } => {
            with_uid!(resp, |uid| store.upsert_blacklist_entry(&uid, &input));
        }
        StorageCmd::DeleteBlacklistEntry {
            blocked_user_id,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .delete_blacklist_entry(&uid, blocked_user_id));
        }
        StorageCmd::ListBlacklistEntries {
            limit,
            offset,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .list_blacklist_entries(&uid, limit, offset));
        }
        StorageCmd::UpsertGroup { input, resp } => {
            with_uid!(resp, |uid| store.upsert_group(&uid, &input));
        }
        StorageCmd::UpsertGroupBatch { input, resp } => {
            with_uid!(resp, |uid| store.upsert_group_batch(&uid, &input));
        }
        StorageCmd::GetGroupById { group_id, resp } => {
            with_uid!(resp, |uid| store.get_group_by_id(&uid, group_id));
        }
        StorageCmd::ListGroups {
            limit,
            offset,
            resp,
        } => {
            with_uid!(resp, |uid| store.list_groups(&uid, limit, offset));
        }
        StorageCmd::ApplyMemberBatch { changes, resp } => {
            with_uid!(resp, |uid| store.apply_member_batch(&uid, &changes));
        }
        StorageCmd::UpsertGroupMember { input, resp } => {
            with_uid!(resp, |uid| store.upsert_group_member(&uid, &input));
        }
        StorageCmd::DeleteGroupMember {
            group_id,
            user_id,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .delete_group_member(&uid, group_id, user_id));
        }
        StorageCmd::ListGroupMembers {
            group_id,
            limit,
            offset,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .list_group_members(&uid, group_id, limit, offset));
        }
        StorageCmd::UpsertChannelMember { input, resp } => {
            with_uid!(resp, |uid| store.upsert_channel_member(&uid, &input));
        }
        StorageCmd::ListChannelMembers {
            channel_id,
            channel_type,
            limit,
            offset,
            resp,
        } => {
            with_uid!(resp, |uid| store.list_channel_members(
                &uid,
                channel_id,
                channel_type,
                limit,
                offset
            ));
        }
        StorageCmd::DeleteChannelMember {
            channel_id,
            channel_type,
            member_uid,
            resp,
        } => {
            with_uid!(resp, |uid| store.delete_channel_member(
                &uid,
                channel_id,
                channel_type,
                member_uid
            ));
        }
        StorageCmd::UpsertMessageReaction { input, resp } => {
            with_uid!(resp, |uid| store.upsert_message_reaction(&uid, &input));
        }
        StorageCmd::ListMessageReactions {
            message_id,
            limit,
            offset,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .list_message_reactions(&uid, message_id, limit, offset));
        }
        StorageCmd::RecordMention { input, resp } => {
            with_uid!(resp, |uid| store.record_mention(&uid, &input));
        }
        StorageCmd::GetUnreadMentionCount {
            channel_id,
            channel_type,
            user_id,
            resp,
        } => {
            with_uid!(resp, |uid| store.get_unread_mention_count(
                &uid,
                channel_id,
                channel_type,
                user_id
            ));
        }
        StorageCmd::ListUnreadMentionMessageIds {
            channel_id,
            channel_type,
            user_id,
            limit,
            resp,
        } => {
            with_uid!(resp, |uid| store.list_unread_mention_message_ids(
                &uid,
                channel_id,
                channel_type,
                user_id,
                limit
            ));
        }
        StorageCmd::MarkMentionRead {
            message_id,
            user_id,
            resp,
        } => {
            with_uid!(resp, |uid| store
                .mark_mention_read(&uid, message_id, user_id));
        }
        StorageCmd::MarkAllMentionsRead {
            channel_id,
            channel_type,
            user_id,
            resp,
        } => {
            with_uid!(resp, |uid| store.mark_all_mentions_read(
                &uid,
                channel_id,
                channel_type,
                user_id
            ));
        }
        StorageCmd::GetAllUnreadMentionCounts { user_id, resp } => {
            with_uid!(resp, |uid| store
                .get_all_unread_mention_counts(&uid, user_id));
        }
        StorageCmd::UpsertReminder { input, resp } => {
            with_uid!(resp, |uid| store.upsert_reminder(&uid, &input));
        }
        StorageCmd::ListPendingReminders {
            reminder_uid,
            limit,
            offset,
            resp,
        } => {
            with_uid!(resp, |uid| store.list_pending_reminders(
                &uid,
                reminder_uid,
                limit,
                offset
            ));
        }
        StorageCmd::MarkReminderDone {
            reminder_id,
            done,
            resp,
        } => {
            with_uid!(resp, |uid| store.mark_reminder_done(
                &uid,
                reminder_id,
                done
            ));
        }
        StorageCmd::PutPendingTimelineMutation { mutation, resp } => {
            with_uid!(resp, |uid| store
                .put_pending_timeline_mutation(&uid, &mutation));
        }
        StorageCmd::ListPendingTimelineMutations {
            channel_id,
            channel_type,
            target_server_message_id,
            resp,
        } => {
            with_uid!(resp, |uid| store.list_pending_timeline_mutations(
                &uid,
                channel_id,
                channel_type,
                target_server_message_id
            ));
        }
        StorageCmd::DeletePendingTimelineMutation { mutation, resp } => {
            with_uid!(resp, |uid| store
                .delete_pending_timeline_mutation(&uid, &mutation));
        }
        StorageCmd::KvPut { key, value, resp } => {
            with_uid!(resp, |uid| store.kv_put(&uid, &key, &value));
        }
        StorageCmd::ClearBootstrapBadges { page, resp } => {
            with_uid!(resp, |uid| store.clear_covered_bootstrap_badges(&uid, &page));
        }
        StorageCmd::ObservePage { page, cached, budget, resp } => {
            with_uid!(resp, |uid| store.observe_page(&uid, page, cached, budget));
        }
        StorageCmd::ReadLocalChannels { keys, limit, resp } => {
            with_uid!(resp, |uid| store.read_local_channels(&uid, keys, limit));
        }
        StorageCmd::ChannelSnapshot { id, kind, resp } => {
            with_uid!(resp, |uid| store.channel_snapshot(&uid, id, kind));
        }
        StorageCmd::DifferenceUnread { id, kind, checkpoint, resp } => {
            with_uid!(resp, |uid| (|| {
                // Publish the fully applied prefix before projection, as in the
                // paginated path. Keep all reads in one account/actor turn.
                if let Some(pts) = checkpoint {
                    let key = crate::State::resume_channel_pts_key(id, kind);
                    store.kv_put(&uid, &key, pts.to_string().as_bytes())?;
                }
                if store.covered_zero(&uid, id, kind)? {
                    return Ok(None);
                }
                let Some(channel) = store.get_channel_by_id(&uid, id)? else {
                    return Ok(None);
                };
                let max = store.max_message_pts(&uid, id, kind)?;
                if max == 0 {
                    return Ok(None);
                }
                let keep = store.get_channel_extra(&uid, id, kind)?.map_or(0, |extra| extra.keep_pts);
                // A partial timeline is only a lower bound for unread.
                let unread = if keep >= max {
                    0
                } else {
                    channel.unread_count.max(store.count_materialized_unread(&uid, id, kind)?)
                };
                Ok((unread != channel.unread_count).then_some((channel, unread)))
            })());
        }
        StorageCmd::KvGet { key, resp } => {
            with_uid!(resp, |uid| store.kv_get(&uid, &key));
        }
        StorageCmd::KvDelete { key, resp } => {
            with_uid!(resp, |uid| store.kv_delete(&uid, &key));
        }
        StorageCmd::GetStoragePaths { resp } => {
            with_uid!(resp, |uid| store.ensure_user_storage(&uid));
        }
        StorageCmd::GetStoragePathsForUid { uid, resp } => {
            let _ = resp.send(store.ensure_user_storage(&uid));
        }
        StorageCmd::Shutdown(_) => unreachable!("shutdown handled by storage loop"),
    }
}

fn run_loop(store: LocalStore, rx: mpsc::Receiver<StorageCmd>) {
    // A non-upsert consumed by batch lookahead must re-enter this loop,
    // including shutdown. Acknowledge only after releasing database handles.
    let mut pending = None;
    while let Some(cmd) = pending.take().or_else(|| rx.recv().ok()) {
        match cmd {
            StorageCmd::Shutdown(done) => {
                drop(store);
                if let Some(done) = done {
                    let _ = done.send(());
                }
                break;
            }
            StorageCmd::UpsertRemoteMessageWithResult { input, resp } => {
                // Batch drain: collect consecutive upsert commands.
                let mut batch: Vec<(
                    UpsertRemoteMessageInput,
                    oneshot::Sender<Result<UpsertRemoteMessageResult>>,
                )> = Vec::with_capacity(32);
                batch.push((input, resp));

                while batch.len() < 32 {
                    match rx.try_recv() {
                        Ok(StorageCmd::UpsertRemoteMessageWithResult { input, resp }) => {
                            batch.push((input, resp));
                        }
                        Ok(other) => {
                            pending = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }

                flush_upsert_batch(&store, batch);
            }
            other => handle_single_cmd(&store, other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_seen_by_batch_lookahead_releases_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open_at(dir.path().to_owned()).unwrap();
        store.load_current_uid().unwrap();
        let (tx, rx) = mpsc::channel();
        let (resp, mut result) = oneshot::channel();
        tx.send(StorageCmd::UpsertRemoteMessageWithResult {
            input: UpsertRemoteMessageInput::default(),
            resp,
        })
        .unwrap();
        let (done, mut closed) = oneshot::channel();
        tx.send(StorageCmd::Shutdown(Some(done))).unwrap();
        let (resp, mut late) = oneshot::channel();
        tx.send(StorageCmd::LoadCurrentUid { resp }).unwrap();
        drop(tx);

        run_loop(store, rx);
        assert!(result.try_recv().is_ok());
        closed.try_recv().expect("shutdown acknowledged");
        assert!(matches!(
            late.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        let reopened = LocalStore::open_at(dir.path().to_owned()).unwrap();
        reopened.load_current_uid().unwrap();
    }
}
