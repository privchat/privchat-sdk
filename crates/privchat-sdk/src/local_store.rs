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

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn resolve_group_member_display_name(
    group_alias: Option<&str>,
    user_alias: Option<&str>,
    nickname: Option<&str>,
    username: Option<&str>,
    user_id: u64,
) -> String {
    non_blank(group_alias)
        .or_else(|| non_blank(user_alias))
        .or_else(|| non_blank(nickname))
        .or_else(|| non_blank(username))
        .map(str::to_owned)
        .unwrap_or_else(|| user_id.to_string())
}

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use hkdf::Hkdf;
use rand::RngCore;
use refinery::embed_migrations;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    Error, LoginResult, MentionInput, NewMessage, PendingTimelineMutation, Result, SessionSnapshot,
    StoredBlacklistEntry, StoredChannel, StoredChannelExtra, StoredChannelMember, StoredFriend,
    StoredGroup, StoredGroupMember, StoredMessage, StoredMessageExtra, StoredMessageReaction,
    StoredReminder, StoredUser, UnreadMentionCount, UpsertBlacklistInput, UpsertChannelExtraInput,
    UpsertChannelInput, UpsertChannelMemberInput, UpsertFriendInput, UpsertGroupInput,
    UpsertGroupMemberInput, UpsertMessageReactionInput, UpsertReminderInput,
    UpsertRemoteMessageInput, UpsertRemoteMessageResult, UpsertUserInput,
};

mod embedded {
    use super::embed_migrations;
    embed_migrations!("migrations");
}

const STORAGE_SCHEMA_VERSION: i32 = 1;
const WRAP_VERSION: i32 = 1;
const WRAP_ALG: &str = "HKDF-SHA256+AES-256-GCM";
const TOKEN_ALG: &str = "AES-256-GCM";

const GLOBAL_TREE_INSTALL: &str = "install";
const GLOBAL_TREE_ACCOUNTS: &str = "accounts";

const ACCOUNT_TREE_META: &str = "meta";
const ACCOUNT_TREE_PROFILE: &str = "profile";
const ACCOUNT_TREE_WRAP: &str = "wrap";
const ACCOUNT_TREE_AUTH: &str = "auth";
const ACCOUNT_TREE_KV: &str = "kv";
/// Same period sled uses for its own flusher on the platforms where it runs one.
const SLED_FLUSH_EVERY: std::time::Duration = std::time::Duration::from_millis(500);
/// The platforms sled 0.34 starts a periodic flusher on (`Db::start_inner`); see
/// [`LocalStore::spawn_periodic_flusher`].
const SLED_RUNS_OWN_FLUSHER: bool = cfg!(any(
    windows,
    target_os = "linux",
    target_os = "macos",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
));
const PENDING_TIMELINE_MUTATION_PREFIX: &str = "__pending_timeline_mutation__:v1";

/// 用户资料 upsert。
///
/// 两类写入方，按**字段归属**区分权限（ENTITY_INVALIDATION_SYNC_SPEC §4.2）：
///
/// * **带版本的权威快照**（`version > 0`，user 实体同步或详情响应）——正常参与版本
///   比较：不比本地旧才生效，生效后推进 `version`。详情响应因此必须带服务端那次读取的
///   `sync_version`，否则晚到的旧响应会盖掉新资料却留下新版本号。
/// * **无版本写入**（`version = 0`，如只知道账号名的频道成员行）——它不是"弱一点的
///   版本"，而是**根本不拥有这个字段的序列**。所以对 user 实体拥有的字段
///   （nickname / avatar / user_type）：本地还没有权威快照（`version = 0`）时可以填，
///   一旦有了就完全不许碰，**包括权威写下的空值**。username / alias 归属别处
///   （D5：别人的 username 由 friend 实体携带），本地缺就可以补。
///
/// 「本地是空的」不构成写入许可：权威清空也是一个值。user v61 把头像清了，一条带着
/// 上周头像 URL 的频道成员行若把它填回去，本地就成了「v61 的版本号 + 复活的内容」，
/// 而 61 已被记为见过，之后任何同步都纠不回来。
///
/// 字段三态：NULL = 本次没有这个字段的信息；空串 = 权威说它是空的（清除）；其它 = 新值。
/// `avatar` 列 NOT NULL，用 ?11 标志位承载「是否提供」。
const UPSERT_USER_SQL: &str = "INSERT INTO user (
        user_id, username, nickname, alias, avatar,
        user_type, is_deleted, channel_id, version, updated_at, profile_snapshot
     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, CASE WHEN ?9 > 0 THEN 1 ELSE 0 END)
     ON CONFLICT(user_id) DO UPDATE SET
        username=CASE
            WHEN excluded.username IS NULL THEN user.username
            WHEN ?9 = 0 AND COALESCE(user.username, '') <> '' THEN user.username
            ELSE excluded.username END,
        alias=CASE
            WHEN excluded.alias IS NULL THEN user.alias
            WHEN ?9 = 0 AND COALESCE(user.alias, '') <> '' THEN user.alias
            ELSE excluded.alias END,
        channel_id=CASE
            WHEN ?9 = 0 AND COALESCE(user.channel_id, '') <> '' THEN user.channel_id
            ELSE excluded.channel_id END,
        -- 以下三列归 user 实体所有：无版本写入只在本地尚无权威快照时可填。
        --
        -- 判据是 profile_snapshot 而不是 version。version 只表示快照在序列里的位置,
        -- 被写坏时要能安全归零;有没有快照是另一件事,必须单独记 —— 否则修版本号就等于
        -- 把这行降级成从没同步过,一条只知道账号名的部分写入又能把昵称头像填回去。
        nickname=CASE
            WHEN excluded.nickname IS NULL THEN user.nickname
            WHEN ?9 = 0 AND user.profile_snapshot = 1 THEN user.nickname
            ELSE excluded.nickname END,
        avatar=CASE
            WHEN ?11 = 0 THEN user.avatar
            WHEN ?9 = 0 AND user.profile_snapshot = 1 THEN user.avatar
            ELSE excluded.avatar END,
        user_type=CASE
            WHEN ?9 = 0 AND user.profile_snapshot = 1 THEN user.user_type
            WHEN ?9 = 0 AND user.user_type <> 0 THEN user.user_type
            ELSE excluded.user_type END,
        -- 带版本的权威写入落地即置位；无版本写入不改变它。
        profile_snapshot=CASE WHEN ?9 > 0 THEN 1 ELSE user.profile_snapshot END,
        -- 头像被权威清空 ⇒ 缓存引用一起归零（AVATAR_CACHE_SPEC §2.1）。
        -- 留着 avatar_local_path 就是删了头像还继续显示上周下载的那张图。
        avatar_cached_url=CASE
            WHEN ?11 = 1 AND excluded.avatar = ''
                 AND NOT (?9 = 0 AND user.profile_snapshot = 1)
                THEN '' ELSE user.avatar_cached_url END,
        avatar_local_path=CASE
            WHEN ?11 = 1 AND excluded.avatar = ''
                 AND NOT (?9 = 0 AND user.profile_snapshot = 1)
                THEN '' ELSE user.avatar_local_path END,
        is_deleted=CASE WHEN ?9 = 0 THEN user.is_deleted ELSE excluded.is_deleted END,
        version=MAX(user.version, excluded.version),
        updated_at=excluded.updated_at
     WHERE excluded.version = 0 OR excluded.version >= user.version";

const K_SCHEMA_VERSION: &[u8] = b"schema_version";
const K_DEVICE_ID: &[u8] = b"device_id";
const K_INSTALL_SECRET: &[u8] = b"install_secret";
const K_CREATED_AT: &[u8] = b"created_at";
const K_ACTIVE_UID: &[u8] = b"active_uid";
const K_UID: &[u8] = b"uid";
const K_LAST_LOGIN_AT: &[u8] = b"last_login_at";
const K_BOOTSTRAP_COMPLETED: &[u8] = b"bootstrap_completed";
const K_WRAP_VERSION: &[u8] = b"wrap_version";
const K_WRAP_ALG: &[u8] = b"wrap_alg";
const K_USER_WRAP_ENABLED: &[u8] = b"user_wrap_enabled";
const K_USER_WRAP_VERSION: &[u8] = b"user_wrap_version";
const K_PROFILE_UPDATED_AT: &[u8] = b"profile_updated_at";
const K_MASTER_KEY_WRAPPED: &[u8] = b"master_key_wrapped";
const K_MASTER_KEY_NONCE: &[u8] = b"master_key_nonce";
const K_ACCESS_TOKEN_ALG: &[u8] = b"access_token_alg";
const K_ACCESS_TOKEN_ENC: &[u8] = b"access_token_enc";
const K_ACCESS_TOKEN_NONCE: &[u8] = b"access_token_nonce";
// Refresh token 由业务层（client app）持有，SDK 不再持久化（TOKEN_REFRESH_SPEC v1.0 §4）。
// K_REFRESH_TOKEN_ALG / _ENC / _NONCE 字段 v0.2 之前被 SDK 内部 auto-refresh 用过，
// C1 之后已无任何调用方读它们。C4 阶段从 save_login 移除写入，相关 helper 一并删除。
const K_TOKEN_EXPIRE_AT: &[u8] = b"token_expire_at";
const K_DEVICE_ID_CURRENT: &[u8] = b"device_id";

#[derive(Debug, Clone)]
struct InstallState {
    device_id: String,
    install_secret: [u8; 32],
}

/// 撤回一条消息时，判断"它该不该从未读角标里扣掉"所需要的全部事实。
///
/// 单独拎成一个结构是因为它们必须在消息被改写成「消息已撤回」**之前**读出来——
/// 那条 UPDATE 会把 `type` 置 0，事后再查就分不出原本是不是系统消息了。
#[derive(Debug, Clone, Copy)]
struct RevokedMessageFacts {
    channel_id: i64,
    channel_type: i32,
    from_uid: i64,
    pts: i64,
    message_type: i32,
}

#[derive(Debug, Clone)]
struct EncryptedBlob {
    ciphertext: Vec<u8>,
    nonce: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalAccountEntry {
    pub uid: String,
    pub created_at: i64,
    pub last_login_at: i64,
    /// 该账号的展示名（nickname）。**跨账号读不到对方的资料库**，所以这份显示名
    /// 必须冗余在全局账号注册表里，否则切换账号列表只能退化成 uid。
    pub display_name: Option<String>,
    /// 该账号的 username，展示优先级低于 nickname、高于 uid。
    pub username: Option<String>,
    /// 该账号上次使用的登录方式（如 "BUILTIN" / "PLATFORM"）。
    pub login_mode: Option<String>,
    /// 该账号上次登录时填的标识：账密模式是 username，短信模式是手机号。
    /// 会话失效需要重新登录时用它回填表单——让用户重打一遍自己刚用过的账号
    /// 是没有必要的摩擦。
    pub login_identifier: Option<String>,
}

#[cfg(unix)]
fn ensure_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path)
        .map_err(|e| Error::Storage(format!("create dir {}: {e}", path.display())))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| Error::Storage(format!("set dir mode 700 {}: {e}", path.display())))?;
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .map_err(|e| Error::Storage(format!("create dir {}: {e}", path.display())))?;
    Ok(())
}

fn get_string(tree: &sled::Tree, key: &[u8]) -> Result<Option<String>> {
    let value = tree
        .get(key)
        .map_err(|e| Error::Storage(format!("read key {}: {e}", String::from_utf8_lossy(key))))?;
    match value {
        Some(bytes) => {
            let s = String::from_utf8(bytes.to_vec()).map_err(|e| {
                Error::Storage(format!(
                    "key {} is not valid utf8: {e}",
                    String::from_utf8_lossy(key)
                ))
            })?;
            Ok(Some(s))
        }
        None => Ok(None),
    }
}

fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn i32_to_be_bytes(v: i32) -> Vec<u8> {
    v.to_be_bytes().to_vec()
}

fn i64_to_be_bytes(v: i64) -> Vec<u8> {
    v.to_be_bytes().to_vec()
}

fn i32_from_be_slice(raw: &[u8]) -> Result<i32> {
    let arr: [u8; 4] = raw
        .try_into()
        .map_err(|_| Error::Storage("invalid i32 bytes length".to_string()))?;
    Ok(i32::from_be_bytes(arr))
}

fn derive_wrap_key(install: &InstallState, uid: &str) -> Result<[u8; 32]> {
    let hk = Hkdf::<Sha256>::new(
        Some(install.device_id.as_bytes()),
        install.install_secret.as_slice(),
    );
    let mut out = [0u8; 32];
    let info = format!("privchat.wrap.master_key|v=1|uid={uid}");
    hk.expand(info.as_bytes(), &mut out)
        .map_err(|e| Error::Storage(format!("derive wrap key: {e}")))?;
    Ok(out)
}

fn wrap_aad(uid: &str) -> String {
    format!(
        "privchat|purpose=wrap_master_key|uid={uid}|wrap_version={WRAP_VERSION}|schema={STORAGE_SCHEMA_VERSION}"
    )
}

fn token_aad(uid: &str, purpose: &str) -> String {
    format!("privchat|purpose={purpose}|uid={uid}|schema={STORAGE_SCHEMA_VERSION}")
}

/// AVATAR_CACHE_SPEC P1: user 行头像缓存状态投影（avatar_cache 模块专用）。
#[derive(Debug, Clone, Default)]
pub struct UserAvatarCacheRow {
    /// 本地缓存文件对应的源 URL；与最新 avatar 不等 ⇒ 缓存过期。
    pub avatar_cached_url: String,
    /// 本地缓存文件绝对路径；空 = 未缓存。
    pub avatar_local_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoragePaths {
    pub user_root: PathBuf,
    pub db_path: PathBuf,
    pub kv_path: PathBuf,
    pub queue_root: PathBuf,
    pub normal_queue_path: PathBuf,
    pub file_queue_paths: Vec<PathBuf>,
    pub media_root: PathBuf,
}

impl StoragePaths {
    pub fn for_user(base: &Path, uid: &str) -> Self {
        let user_root = base.join("users").join(uid);
        let db_path = user_root.join("privchat.db");
        let kv_path = user_root.join("account.kv");
        let queue_root = user_root.join("queues");
        let normal_queue_path = queue_root.join("normal");
        let file_queue_paths = vec![
            queue_root.join("file-0"),
            queue_root.join("file-1"),
            queue_root.join("file-2"),
        ];
        let media_root = user_root.join("media");
        Self {
            user_root,
            db_path,
            kv_path,
            queue_root,
            normal_queue_path,
            file_queue_paths,
            media_root,
        }
    }
}

pub(crate) const MEMBER_BATCH_LIMIT: usize = 64;

pub(crate) enum MemberChange {
    Upsert(UpsertGroupMemberInput),
    Delete(u64, u64),
}

#[derive(Clone)]
pub struct LocalStore {
    base_dir: Arc<PathBuf>,
    account_dbs: Arc<Mutex<HashMap<String, sled::Db>>>,
    global_db: Arc<Mutex<Option<sled::Db>>>,
    sqlite_conns: Arc<Mutex<HashMap<String, Connection>>>,
    /// 本进程已经搬过旧 sled 队列的用户。搬运本身幂等，这里只是免得每次
    /// `ensure_user_storage` 都去扫一遍队列目录。
    queues_migrated: Arc<Mutex<HashSet<String>>>,
}

/// 旧 sled 队列搬运的结果。`remaining > 0` 表示还有项没搬走，本进程后续
/// 触发必须继续尝试——记为完成会把它们晾到下次重启。
#[derive(Debug, Clone, Copy)]
pub struct SledQueueMigration {
    pub moved: usize,
    /// 瞬时失败、留在旧队列等本进程后续重试的项。
    pub remaining: usize,
    /// 永久坏项：已从旧队列移除，对应消息标为本地失败。计数用于 telemetry。
    pub quarantined: usize,
}

pub(crate) struct TimelineApply {
    pub(crate) message: UpsertRemoteMessageResult,
    pub(crate) hydrate_peer: Option<u64>,
}

/// A guard that returns the connection to the cache when dropped
pub struct ConnGuard<'a> {
    conn: Option<Connection>,
    uid: String,
    store: &'a LocalStore,
}

impl<'a> std::ops::Deref for ConnGuard<'a> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().unwrap()
    }
}

impl<'a> std::ops::DerefMut for ConnGuard<'a> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().unwrap()
    }
}

impl<'a> Drop for ConnGuard<'a> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            if let Ok(mut cache) = self.store.sqlite_conns.lock() {
                cache.insert(self.uid.clone(), conn);
            }
        }
    }
}

/// 进 `searchable_word` 列（本地搜索源）的内容——**只有文本消息**才有资格。
///
/// 🔴 系统/媒体消息的 content 是结构化 JSON（模板引用、file_id…）。把它写进
/// searchable_word，本地搜索就会把协议内部结构当聊天记录端给用户（生产实拍：
/// 搜 "Test" 命中一条 system.friend_request 的原始 JSON）。服务端索引同规则
/// （message_repo `AND m.message_type = 0`），两层必须一致。
fn searchable_word_gate(message_type: i32, searchable_word: &str) -> String {
    if message_type == 0 {
        searchable_word.to_string()
    } else {
        String::new()
    }
}

#[cfg(test)]
thread_local! {
    static USER_DB_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Maximum rows returned by the channel keyset scan.
pub(crate) const CHANNEL_SCAN_LIMIT: usize = 500;

impl LocalStore {
    fn current_user_file(&self) -> PathBuf {
        self.base_dir().join("current_user")
    }

    pub fn open_at(base: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&base)
            .map_err(|e| Error::Storage(format!("create data dir: {e}")))?;
        let store = Self {
            base_dir: Arc::new(base),
            account_dbs: Arc::new(Mutex::new(HashMap::new())),
            global_db: Arc::new(Mutex::new(None)),
            sqlite_conns: Arc::new(Mutex::new(HashMap::new())),
            queues_migrated: Arc::new(Mutex::new(HashSet::new())),
        };
        if !SLED_RUNS_OWN_FLUSHER {
            store.spawn_periodic_flusher(SLED_FLUSH_EVERY)?;
        }
        Ok(store)
    }

    /// Flush every open sled database on a timer.
    ///
    /// 🔴 sled 0.34 starts its own periodic flusher only on windows / linux / macos / BSD
    /// (`Db::start_inner`). iOS and Android are not on that list, so there a write sits in
    /// memory until something calls `flush()` explicitly, and the OS killing the app — the
    /// normal way a mobile app ends — loses it. Sync versions, channel pts, the
    /// first-screen hydration marks and group settings all went that way: every cold start
    /// re-synced and re-fetched as if the device were new. This restores sled's desktop
    /// behaviour (same 500ms period) for every write, rather than flushing at each call site.
    ///
    /// Holds only weak references: the thread ends when the store is dropped, and an account
    /// database removed from the map (logout) is no longer touched.
    fn spawn_periodic_flusher(&self, every: std::time::Duration) -> Result<()> {
        let account_dbs = Arc::downgrade(&self.account_dbs);
        let global_db = Arc::downgrade(&self.global_db);
        std::thread::Builder::new()
            .name("privchat-sled-flusher".to_string())
            .spawn(move || loop {
                std::thread::sleep(every);
                let (Some(account_dbs), Some(global_db)) =
                    (account_dbs.upgrade(), global_db.upgrade())
                else {
                    return;
                };
                // Clone the handles out so no lock is held across the fsync.
                let mut dbs: Vec<sled::Db> = match account_dbs.lock() {
                    Ok(guard) => guard.values().cloned().collect(),
                    Err(_) => return,
                };
                if let Ok(guard) = global_db.lock() {
                    dbs.extend(guard.iter().cloned());
                }
                drop((account_dbs, global_db));
                for db in dbs {
                    if let Err(e) = db.flush() {
                        tracing::warn!(error = %e, "periodic sled flush failed");
                    }
                }
            })
            .map(|_| ())
            .map_err(|e| Error::Storage(format!("spawn sled flusher: {e}")))
    }

    pub fn open_default() -> Result<Self> {
        let base = std::env::var("PRIVCHAT_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                PathBuf::from(home).join(".privchat-rust")
            });
        Self::open_at(base)
    }

    pub fn base_dir(&self) -> &Path {
        self.base_dir.as_path()
    }

    fn global_root(&self) -> PathBuf {
        self.base_dir().join("global")
    }

    fn global_kv_path(&self) -> PathBuf {
        self.global_root().join("global.kv")
    }

    fn open_global_db(&self) -> Result<sled::Db> {
        let mut guard = self
            .global_db
            .lock()
            .map_err(|_| Error::Storage("lock global_db failed".to_string()))?;
        if let Some(db) = guard.as_ref() {
            return Ok(db.clone());
        }
        ensure_private_dir(&self.global_root())?;
        let path = self.global_kv_path();
        ensure_private_dir(&path)?;
        let db = Self::open_db(&path)?;
        *guard = Some(db.clone());
        Ok(db)
    }

    fn open_account_db(&self, uid: &str) -> Result<sled::Db> {
        self.open_account_db_for(uid, false)
    }

    fn open_account_db_for(&self, uid: &str, session_read: bool) -> Result<sled::Db> {
        let mut guard = self
            .account_dbs
            .lock()
            .map_err(|_| Error::Storage("lock account_dbs failed".to_string()))?;
        if let Some(db) = guard.get(uid) {
            return Ok(db.clone());
        }
        // Existing Android sessions live in sled. Let conn_for_user prepare
        // SQLite (including legacy outbox migration) before the first SQL read.
        // Missing or legacy layouts still need directory and path migration.
        let paths = self.storage_paths(uid);
        let defer_messages = session_read
            && cfg!(target_os = "android")
            && paths.kv_path.join("db").is_file()
            && paths.db_path.is_file();
        if !defer_messages {
            self.ensure_user_storage(uid)?;
        }
        let db = Self::open_db(&paths.kv_path)?;
        guard.insert(uid.to_string(), db.clone());
        Ok(db)
    }

    fn account_tree(&self, uid: &str, tree_name: &str) -> Result<sled::Tree> {
        let db = self.open_account_db(uid)?;
        db.open_tree(tree_name)
            .map_err(|e| Error::Storage(format!("open account tree {tree_name}: {e}")))
    }

    fn get_install_state(&self) -> Result<InstallState> {
        let db = self.open_global_db()?;
        let install = db
            .open_tree(GLOBAL_TREE_INSTALL)
            .map_err(|e| Error::Storage(format!("open install tree: {e}")))?;
        let device_id = get_string(&install, K_DEVICE_ID)?;
        let install_secret = install
            .get(K_INSTALL_SECRET)
            .map_err(|e| Error::Storage(format!("read install secret: {e}")))?;
        if let (Some(device_id), Some(secret)) = (device_id, install_secret) {
            let install_secret: [u8; 32] = secret.as_ref().try_into().map_err(|_| {
                Error::Storage("invalid install secret length, expect 32 bytes".to_string())
            })?;
            return Ok(InstallState {
                device_id,
                install_secret,
            });
        }

        let now = chrono::Utc::now().timestamp_millis();
        let device_id = random_hex(16);
        let mut install_secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut install_secret);
        install
            .insert(K_SCHEMA_VERSION, i32_to_be_bytes(STORAGE_SCHEMA_VERSION))
            .map_err(|e| Error::Storage(format!("save install schema: {e}")))?;
        install
            .insert(K_DEVICE_ID, device_id.as_bytes())
            .map_err(|e| Error::Storage(format!("save install device_id: {e}")))?;
        install
            .insert(K_INSTALL_SECRET, install_secret.as_slice())
            .map_err(|e| Error::Storage(format!("save install secret: {e}")))?;
        install
            .insert(K_CREATED_AT, i64_to_be_bytes(now))
            .map_err(|e| Error::Storage(format!("save install created_at: {e}")))?;
        Ok(InstallState {
            device_id,
            install_secret,
        })
    }

    pub fn storage_paths(&self, uid: &str) -> StoragePaths {
        StoragePaths::for_user(self.base_dir(), uid)
    }

    pub fn ensure_user_storage(&self, uid: &str) -> Result<StoragePaths> {
        let paths = self.storage_paths(uid);
        std::fs::create_dir_all(&paths.user_root)
            .map_err(|e| Error::Storage(format!("create user root: {e}")))?;
        let legacy_db_path = paths.user_root.join("messages.db");
        if legacy_db_path.exists() && !paths.db_path.exists() {
            std::fs::rename(&legacy_db_path, &paths.db_path)
                .map_err(|e| Error::Storage(format!("migrate db path: {e}")))?;
            let legacy_wal = paths.user_root.join("messages.db-wal");
            let legacy_shm = paths.user_root.join("messages.db-shm");
            let new_wal = paths.user_root.join("privchat.db-wal");
            let new_shm = paths.user_root.join("privchat.db-shm");
            if legacy_wal.exists() {
                let _ = std::fs::rename(&legacy_wal, &new_wal);
            }
            if legacy_shm.exists() {
                let _ = std::fs::rename(&legacy_shm, &new_shm);
            }
        }
        let legacy_kv_path = paths.user_root.join("kv");
        if legacy_kv_path.exists() && !paths.kv_path.exists() {
            std::fs::rename(&legacy_kv_path, &paths.kv_path)
                .map_err(|e| Error::Storage(format!("migrate kv path: {e}")))?;
        }
        std::fs::create_dir_all(&paths.kv_path)
            .map_err(|e| Error::Storage(format!("create kv path: {e}")))?;
        std::fs::create_dir_all(&paths.queue_root)
            .map_err(|e| Error::Storage(format!("create queue root: {e}")))?;
        std::fs::create_dir_all(&paths.media_root)
            .map_err(|e| Error::Storage(format!("create media root: {e}")))?;
        for p in &paths.file_queue_paths {
            std::fs::create_dir_all(p)
                .map_err(|e| Error::Storage(format!("create file queue path: {e}")))?;
        }
        std::fs::create_dir_all(&paths.normal_queue_path)
            .map_err(|e| Error::Storage(format!("create normal queue path: {e}")))?;
        // Keep the migrated connection private until the queue migration has run.
        // A checked-out connection is absent from the cache and cannot be shared.
        let cached = self
            .sqlite_conns
            .lock()
            .map_err(|_| Error::Storage("sqlite cache lock poisoned".into()))?
            .remove(uid);
        let mut ready = match cached {
            Some(conn) if paths.db_path.is_file() => {
                // Explicit ensure calls must still repair legacy user versions.
                Self::repair_polluted_user_versions(&conn)?;
                conn
            }
            _ => self.init_user_db(uid, &paths.db_path)?,
        };

        // 迁移必须在任何人读 outbox 之前完成，否则从旧版本升上来的用户，
        // sled 里那些还没发出的消息就一直没人消费——表现为几条永远「发送中」。
        let already = {
            let guard = self
                .queues_migrated
                .lock()
                .map_err(|_| Error::Storage("queues_migrated lock poisoned".to_string()))?;
            guard.contains(uid)
        };
        if !already {
            // 只有**确认旧队列已空**才记为完成。部分失败（比如某条缺
            // local_message_id）时不记，本进程后续任何一次触发都会继续搬——
            // 否则那几条消息要等到用户重启 App 才有人管。
            match Self::migrate_prepared_queues(&mut ready, &paths) {
                Ok(outcome) => {
                    if outcome.moved > 0 {
                        tracing::info!(
                            uid,
                            moved = outcome.moved,
                            "migrated legacy sled queue items into outbox"
                        );
                    }
                    if outcome.remaining == 0 {
                        if let Ok(mut guard) = self.queues_migrated.lock() {
                            guard.insert(uid.to_string());
                        }
                    } else {
                        tracing::warn!(
                            uid,
                            remaining = outcome.remaining,
                            "legacy queue partially migrated; will retry in this process"
                        );
                    }
                }
                Err(e) => {
                    // 不阻断启动，也不标记完成——下次触发继续试。
                    tracing::warn!(uid, error = %e, "legacy queue migration failed");
                }
            }
        }
        self.sqlite_conns
            .lock()
            .map_err(|_| Error::Storage("sqlite cache lock poisoned".into()))?
            .insert(uid.to_owned(), ready);
        Ok(paths)
    }

    fn init_user_db(&self, uid: &str, db_path: &Path) -> Result<Connection> {
        #[cfg(test)]
        USER_DB_OPENS.set(USER_DB_OPENS.get() + 1);
        let mut conn =
            Connection::open(db_path).map_err(|e| Error::Storage(format!("open db: {e}")))?;
        let key = Self::derive_encryption_key(uid);
        conn.pragma_update(None, "key", &key)
            .map_err(|e| Error::Storage(format!("set db key: {e}")))?;

        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| Error::Storage(format!("set wal: {e}")))?;
        let default_sync: i64 = conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .map_err(|e| Error::Storage(format!("read default sync: {e}")))?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(|e| Error::Storage(format!("set sync: {e}")))?;

        // 🔴 1.0.0 beta1 把 22 条历史迁移合并成了单条 V1 基线，所以**装着旧版本的
        // 设备升上来时，账本里全是编号远大于 1 的旧迁移**。refinery 见到这种账本
        // 会判定发散并整体失败——那意味着用户升级后直接打不开数据库。
        //
        // 本地库是缓存不是真源（消息历史以服务端为权威），所以这里删库重建。
        // 代价说清楚：**还没发出去的 outbox 消息会跟着没**。这是 beta1 一次性的
        // 断代成本，换的是不用把 22 条迁移的修复逻辑永远背下去。
        if Self::has_pre_baseline_ledger(&conn)? {
            tracing::warn!(
                uid,
                "本地库来自 1.0.0 beta1 之前的版本，重建：未发送的消息会丢失"
            );
            drop(conn);
            Self::remove_db_files(db_path)?;
            conn =
                Connection::open(db_path).map_err(|e| Error::Storage(format!("open db: {e}")))?;
            conn.pragma_update(None, "key", &key)
                .map_err(|e| Error::Storage(format!("set db key: {e}")))?;
            conn.pragma_update(None, "journal_mode", "WAL")
                .map_err(|e| Error::Storage(format!("set wal: {e}")))?;
            conn.pragma_update(None, "synchronous", "NORMAL")
                .map_err(|e| Error::Storage(format!("set sync: {e}")))?;
        }

        embedded::migrations::runner()
            .run(&mut conn)
            .map_err(|e| Error::Storage(format!("run migrations: {e}")))?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS auth_session (
                id INTEGER PRIMARY KEY CHECK(id=1),
                user_id INTEGER NOT NULL,
                token TEXT NOT NULL,
                device_id TEXT NOT NULL,
                bootstrap_completed INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL
            );",
        )
        .map_err(|e| Error::Storage(format!("create auth_session: {e}")))?;

        // Keep these optional access paths outside the migration ledger.
        // Older beta clients rebuild any database with a version above 1.
        // Do not change the partial UNIQUE index: pending messages may share 0.
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS msg_lookup_server_id ON message(server_message_id);
             CREATE INDEX IF NOT EXISTS msg_channel_preview ON message(
                 channel_id, channel_type,
                 COALESCE(pts, 0) DESC,
                 CASE WHEN COALESCE(server_message_id, 0) <= 0 THEN 1 ELSE 0 END DESC,
                 COALESCE(server_message_id, 0) DESC, id DESC
             );",
        )
        .map_err(|e| Error::Storage(format!("index message lookups: {e}")))?;

        Self::repair_polluted_user_versions(&conn)?;
        // NORMAL is for initialization only. Match the original fresh reader.
        conn.pragma_update(None, "synchronous", default_sync)
            .map_err(|e| Error::Storage(format!("restore sync: {e}")))?;
        Ok(conn)
    }

    /// 修复被写坏的 `user.version`，并补上 `profile_snapshot` 列。
    ///
    /// `user.version` 一列同时承担了两件事：**有没有权威快照**（决定无版本写入能不能
    /// 填 nickname/avatar）和**快照在实体序列里的位置**（决定新写入能不能覆盖）。
    /// 两件事绑在一起，就没法安全地修一个被写坏的版本号——归零会让它变成"从没同步过"，
    /// 于是一条只知道账号名的部分写入又能把昵称头像填回去。
    ///
    /// 拆开之后修复才成立：`profile_snapshot=1` 记住"这行有过权威资料"，`version` 只
    /// 表示位置，归零 = "位置未知"，下一条权威资料照样能落地。
    ///
    /// 两类脏数据：
    /// * **时间戳量级**（旧 FFI 把 `updated_at` 当版本写进来）——`>= 1e12` 一眼可辨。
    /// * **同量级**（好友关系版本 / 成员版本写进了 user 序列）——数值和真实
    ///   `sync_version` 一样是几十几百，**无法从数值上区分**。对这类只能整体归零：
    ///   位置信息本来就已经不可信，留着它反而会挡住真正的更新。内容不动。
    fn repair_polluted_user_versions(conn: &Connection) -> Result<()> {
        // 加列：老库没有这一列，ALTER 失败 = 已经加过。
        let _ = conn.execute(
            "ALTER TABLE \"user\" ADD COLUMN profile_snapshot INTEGER NOT NULL DEFAULT 0",
            [],
        );
        // 首次升级：已经有名字或头像的行，其资料只可能来自权威来源，标记之。
        // 这一步幂等（后续再跑时这些行已经是 1）。
        conn.execute(
            "UPDATE \"user\" SET profile_snapshot = 1
             WHERE profile_snapshot = 0
               AND (COALESCE(nickname, '') <> '' OR COALESCE(avatar, '') <> '')",
            [],
        )
        .map_err(|e| Error::Storage(format!("mark profile snapshots: {e}")))?;

        const IMPLAUSIBLE_VERSION: i64 = 1_000_000_000_000;
        let stamped = conn
            .execute(
                "UPDATE \"user\" SET version = 0 WHERE version >= ?1",
                params![IMPLAUSIBLE_VERSION],
            )
            .map_err(|e| Error::Storage(format!("repair user versions: {e}")))?;
        if stamped > 0 {
            tracing::warn!(
                repaired = stamped,
                "reset user rows whose version had been overwritten with a timestamp"
            );
        }
        Ok(())
    }

    /// 账本里有没有编号大于基线的迁移 —— 也就是"这个库建于合并之前"。
    ///
    /// 不去解析 refinery 的报错文本：那是它的内部措辞，改一次我们就静默失灵。
    /// 直接读它的账本表，判据是版本号本身。
    fn has_pre_baseline_ledger(conn: &Connection) -> Result<bool> {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name = 'refinery_schema_history'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| Error::Storage(format!("probe migration ledger: {e}")))?;
        if exists == 0 {
            return Ok(false);
        }
        let legacy: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM refinery_schema_history WHERE version > 1",
                [],
                |r| r.get(0),
            )
            .map_err(|e| Error::Storage(format!("read migration ledger: {e}")))?;
        Ok(legacy > 0)
    }

    /// 删库要连 WAL 和 shm 一起删：只删主文件的话，重开时 SQLite 会拿旧 WAL
    /// 去重放，得到一个既不是旧库也不是新库的东西。
    fn remove_db_files(db_path: &Path) -> Result<()> {
        for suffix in ["", "-wal", "-shm"] {
            let p = if suffix.is_empty() {
                db_path.to_path_buf()
            } else {
                PathBuf::from(format!("{}{}", db_path.display(), suffix))
            };
            match std::fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(Error::Storage(format!("remove {}: {e}", p.display())));
                }
            }
        }
        Ok(())
    }

    fn conn_for_user(&self, uid: &str) -> Result<ConnGuard<'_>> {
        // Try to take a cached connection first
        let cached = self
            .sqlite_conns
            .lock()
            .ok()
            .and_then(|mut cache| cache.remove(uid));
        let conn = if let Some(c) = cached {
            c
        } else {
            self.ensure_user_storage(uid)?;
            let prepared = self
                .sqlite_conns
                .lock()
                .map_err(|_| Error::Storage("sqlite cache lock poisoned".into()))?
                .remove(uid);
            match prepared {
                Some(conn) => conn,
                // A concurrent reader may have checked out the just-prepared connection.
                None => {
                    let c = Connection::open(self.storage_paths(uid).db_path)
                        .map_err(|e| Error::Storage(format!("open db: {e}")))?;
                    let key = Self::derive_encryption_key(uid);
                    c.pragma_update(None, "key", &key)
                        .map_err(|e| Error::Storage(format!("set db key: {e}")))?;
                    c
                }
            }
        };
        Ok(ConnGuard {
            conn: Some(conn),
            uid: uid.to_string(),
            store: self,
        })
    }

    // One storage turn, including the durability barrier. ConnAuth usually
    // confirms the credential just saved by login. Compare the decrypted
    // snapshot inside this turn so a concurrent account change cannot race it.
    pub(crate) fn commit_authenticated(
        &self,
        user_id: u64,
        token: String,
        device_id: String,
    ) -> Result<bool> {
        let uid = user_id.to_string();
        let completed = if let Some(session) = self.load_session(&uid)? {
            if session.token != token || session.device_id != device_id {
                self.update_authenticated_session(&uid, &token, &device_id, None)?;
            }
            self.save_current_uid(&uid)?;
            session.bootstrap_completed
        } else {
            // Logout removes credentials but retains the bootstrap watermark.
            let completed = self.load_bootstrap_completed(&uid)?;
            self.save_login(&uid, &LoginResult {
                user_id,
                token,
                device_id,
                refresh_token: None,
                expires_at: 0,
            })?;
            completed
        };
        self.flush_user(&uid)?;
        Ok(completed)
    }

    pub fn save_login(&self, uid: &str, login: &LoginResult) -> Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        let bootstrap_completed = self.load_bootstrap_completed(uid)?;
        let install = self.get_install_state()?;
        let master_key = self.get_or_create_master_key(uid, &install)?;
        let access_blob =
            self.encrypt_user_blob(uid, "access_token", &master_key, login.token.as_bytes())?;
        let account_db = self.open_account_db(uid)?;
        let meta = account_db
            .open_tree(ACCOUNT_TREE_META)
            .map_err(|e| Error::Storage(format!("open meta tree: {e}")))?;
        let profile = account_db
            .open_tree(ACCOUNT_TREE_PROFILE)
            .map_err(|e| Error::Storage(format!("open profile tree: {e}")))?;
        let auth = account_db
            .open_tree(ACCOUNT_TREE_AUTH)
            .map_err(|e| Error::Storage(format!("open auth tree: {e}")))?;

        meta.insert(K_SCHEMA_VERSION, i32_to_be_bytes(STORAGE_SCHEMA_VERSION))
            .map_err(|e| Error::Storage(format!("save schema version: {e}")))?;
        meta.insert(K_WRAP_VERSION, i32_to_be_bytes(WRAP_VERSION))
            .map_err(|e| Error::Storage(format!("save wrap version: {e}")))?;
        meta.insert(K_WRAP_ALG, WRAP_ALG.as_bytes())
            .map_err(|e| Error::Storage(format!("save wrap alg: {e}")))?;
        meta.insert(K_LAST_LOGIN_AT, i64_to_be_bytes(now))
            .map_err(|e| Error::Storage(format!("save last_login_at: {e}")))?;
        meta.insert(
            K_BOOTSTRAP_COMPLETED,
            i32_to_be_bytes(if bootstrap_completed { 1 } else { 0 }),
        )
        .map_err(|e| Error::Storage(format!("save bootstrap completed: {e}")))?;
        meta.insert(K_USER_WRAP_ENABLED, i32_to_be_bytes(0))
            .map_err(|e| Error::Storage(format!("save user_wrap_enabled: {e}")))?;
        meta.insert(K_USER_WRAP_VERSION, i32_to_be_bytes(0))
            .map_err(|e| Error::Storage(format!("save user_wrap_version: {e}")))?;

        profile
            .insert(K_UID, uid.as_bytes())
            .map_err(|e| Error::Storage(format!("save profile uid: {e}")))?;
        profile
            .insert(K_PROFILE_UPDATED_AT, i64_to_be_bytes(now))
            .map_err(|e| Error::Storage(format!("save profile_updated_at: {e}")))?;

        auth.insert(K_ACCESS_TOKEN_ALG, TOKEN_ALG.as_bytes())
            .map_err(|e| Error::Storage(format!("save access token alg: {e}")))?;
        auth.insert(K_ACCESS_TOKEN_ENC, access_blob.ciphertext)
            .map_err(|e| Error::Storage(format!("save access token enc: {e}")))?;
        auth.insert(K_ACCESS_TOKEN_NONCE, access_blob.nonce)
            .map_err(|e| Error::Storage(format!("save access token nonce: {e}")))?;
        auth.insert(K_DEVICE_ID_CURRENT, login.device_id.as_bytes())
            .map_err(|e| Error::Storage(format!("save device_id: {e}")))?;
        // C4: 不再持久化 refresh_token；业务层从 LoginResult.refresh_token 自取自管。
        // 同时清掉 v0.2 / Phase A 残留（migrate path）。
        let _ = auth.remove(b"refresh_token_alg" as &[u8]);
        let _ = auth.remove(b"refresh_token_enc" as &[u8]);
        let _ = auth.remove(b"refresh_token_nonce" as &[u8]);
        auth.insert(
            K_TOKEN_EXPIRE_AT,
            i64_to_be_bytes(i64::try_from(login.expires_at).unwrap_or(i64::MAX)),
        )
        .map_err(|e| Error::Storage(format!("save token expire_at: {e}")))?;
        drop(auth);
        drop(profile);
        drop(meta);
        drop(account_db);

        let global_db = self.open_global_db()?;
        let accounts = global_db
            .open_tree(GLOBAL_TREE_ACCOUNTS)
            .map_err(|e| Error::Storage(format!("open accounts tree: {e}")))?;
        accounts
            .insert(K_SCHEMA_VERSION, i32_to_be_bytes(STORAGE_SCHEMA_VERSION))
            .map_err(|e| Error::Storage(format!("save accounts schema: {e}")))?;
        accounts
            .insert(K_ACTIVE_UID, uid.as_bytes())
            .map_err(|e| Error::Storage(format!("save active uid: {e}")))?;
        let created_key = Self::k_acct_created_at(uid);
        if accounts
            .get(created_key.as_bytes())
            .map_err(|e| Error::Storage(format!("load account created_at: {e}")))?
            .is_none()
        {
            accounts
                .insert(created_key.as_bytes(), i64_to_be_bytes(now))
                .map_err(|e| Error::Storage(format!("save account created_at: {e}")))?;
        }
        let last_login_key = Self::k_acct_last_login(uid);
        accounts
            .insert(last_login_key.as_bytes(), i64_to_be_bytes(now))
            .map_err(|e| Error::Storage(format!("save account last_login_at: {e}")))?;

        self.clear_legacy_session(uid)?;
        self.save_current_uid(uid)?;
        Ok(())
    }

    pub fn set_bootstrap_completed(&self, uid: &str, completed: bool) -> Result<()> {
        let meta = self.account_tree(uid, ACCOUNT_TREE_META)?;
        meta.insert(
            K_BOOTSTRAP_COMPLETED,
            i32_to_be_bytes(if completed { 1 } else { 0 }),
        )
        .map_err(|e| Error::Storage(format!("set bootstrap completed: {e}")))?;
        // 立即 flush：bootstrap_completed 是关键持久状态——它 gate 本地优先读（get_channels 等）
        // 并决定下次启动走增量 resume 还是全量 bootstrap。sled 默认周期刷盘（~500ms），进程被
        // 系统杀/用户划掉会丢掉未刷的写，导致每次冷启动都退回全量同步并挡住本地渲染。
        meta.flush()
            .map_err(|e| Error::Storage(format!("flush bootstrap completed: {e}")))?;
        Ok(())
    }

    pub fn load_session(&self, uid: &str) -> Result<Option<SessionSnapshot>> {
        if let Some(snapshot) = self.load_session_from_account(uid)? {
            return Ok(Some(snapshot));
        }
        let Some(legacy) = self.load_legacy_session(uid)? else {
            return Ok(None);
        };
        let login = LoginResult {
            user_id: legacy.user_id,
            token: legacy.token.clone(),
            device_id: legacy.device_id.clone(),
            refresh_token: None,
            expires_at: 0,
        };
        self.save_login(uid, &login)?;
        self.set_bootstrap_completed(uid, legacy.bootstrap_completed)?;
        Ok(Some(legacy))
    }

    /// 测试用故障注入：把某账号的 access token 密文写坏，使 `load_session` 报错。
    ///
    /// 用来验证「切换账号在任何 IO 失败时都不能留下半切换状态」——这条不变量只有
    /// 让加载真的失败才测得到，光传一个不存在的 uid 走的是更早的校验分支，
    /// 修复前后都会提前返回，抓不到回归。
    #[cfg(test)]
    pub(crate) fn corrupt_session_for_test(&self, uid: &str) -> Result<()> {
        let auth = self.account_tree(uid, ACCOUNT_TREE_AUTH)?;
        auth.insert(K_ACCESS_TOKEN_ENC, &b"not-a-valid-ciphertext"[..])
            .map_err(|e| Error::Storage(format!("corrupt access token: {e}")))?;
        auth.flush()
            .map_err(|e| Error::Storage(format!("flush corrupted auth: {e}")))?;
        Ok(())
    }

    pub fn clear_session(&self, uid: &str) -> Result<()> {
        let auth = self.account_tree(uid, ACCOUNT_TREE_AUTH)?;
        auth.remove(K_ACCESS_TOKEN_ENC)
            .map_err(|e| Error::Storage(format!("clear access token: {e}")))?;
        auth.remove(K_ACCESS_TOKEN_NONCE)
            .map_err(|e| Error::Storage(format!("clear access token nonce: {e}")))?;
        // Clear v0.2 / Phase A refresh_token leftovers (best-effort; SDK no longer writes these).
        let _ = auth.remove(b"refresh_token_enc" as &[u8]);
        let _ = auth.remove(b"refresh_token_nonce" as &[u8]);
        let _ = auth.remove(b"refresh_token_alg" as &[u8]);
        auth.remove(K_DEVICE_ID_CURRENT)
            .map_err(|e| Error::Storage(format!("clear device_id: {e}")))?;
        auth.remove(K_TOKEN_EXPIRE_AT)
            .map_err(|e| Error::Storage(format!("clear token expire_at: {e}")))?;
        // 清除 active_uid，防止重启后 listLocalAccounts 仍返回 isActive=true
        let global_db = self.open_global_db()?;
        let accounts = global_db
            .open_tree(GLOBAL_TREE_ACCOUNTS)
            .map_err(|e| Error::Storage(format!("open accounts tree: {e}")))?;
        if let Some(active) = get_string(&accounts, K_ACTIVE_UID)? {
            if active == uid {
                accounts
                    .remove(K_ACTIVE_UID)
                    .map_err(|e| Error::Storage(format!("clear active uid: {e}")))?;
                global_db
                    .flush()
                    .map_err(|e| Error::Storage(format!("flush global db: {e}")))?;
            }
        }
        self.clear_legacy_session(uid)?;
        Ok(())
    }

    /// 原子更新 access token；不动 refresh_token / device_id。
    /// `expires_at = None` 表示保持原值不变（Command::Authenticate 外部 token 流程用不到新的过期时间）。
    pub fn update_authenticated_session(
        &self,
        uid: &str,
        access_token: &str,
        device_id: &str,
        expires_at: Option<u64>,
    ) -> Result<()> {
        let master_key = self.load_master_key(uid)?;
        let blob =
            self.encrypt_user_blob(uid, "access_token", &master_key, access_token.as_bytes())?;
        let auth = self.account_tree(uid, ACCOUNT_TREE_AUTH)?;
        let mut batch = sled::Batch::default();
        // The token and the device accepted by ConnAuth are one credential.
        // Persist both in the same batch, including when this account already exists.
        batch.insert(K_DEVICE_ID_CURRENT, device_id.as_bytes());
        batch.insert(K_ACCESS_TOKEN_ALG, TOKEN_ALG.as_bytes());
        batch.insert(K_ACCESS_TOKEN_ENC, blob.ciphertext);
        batch.insert(K_ACCESS_TOKEN_NONCE, blob.nonce);
        if let Some(exp) = expires_at {
            batch.insert(
                K_TOKEN_EXPIRE_AT,
                i64_to_be_bytes(i64::try_from(exp).unwrap_or(i64::MAX)).to_vec(),
            );
        }
        auth.apply_batch(batch)
            .map_err(|e| Error::Storage(format!("apply access token batch: {e}")))?;
        Ok(())
    }

    /// 读取当前 access_token（只读，不做 legacy session 迁移；Ok(None) 表示未登录）。
    pub fn load_access_token(&self, uid: &str) -> Result<Option<String>> {
        let auth = self.account_tree(uid, ACCOUNT_TREE_AUTH)?;
        let enc = auth
            .get(K_ACCESS_TOKEN_ENC)
            .map_err(|e| Error::Storage(format!("load access token: {e}")))?;
        let nonce = auth
            .get(K_ACCESS_TOKEN_NONCE)
            .map_err(|e| Error::Storage(format!("load access token nonce: {e}")))?;
        let (Some(enc), Some(nonce)) = (enc, nonce) else {
            return Ok(None);
        };
        let master_key = self.load_master_key(uid)?;
        let plain = self.decrypt_user_blob(
            uid,
            "access_token",
            &master_key,
            enc.as_ref(),
            nonce.as_ref(),
        )?;
        let token = String::from_utf8(plain)
            .map_err(|e| Error::Storage(format!("decode access token utf8: {e}")))?;
        Ok(Some(token))
    }

    fn k_acct_last_login(uid: &str) -> String {
        format!("acct/{uid}/last_login_at")
    }

    fn k_acct_created_at(uid: &str) -> String {
        format!("acct/{uid}/created_at")
    }

    fn k_acct_display_name(uid: &str) -> String {
        format!("acct/{uid}/display_name")
    }

    fn k_acct_username(uid: &str) -> String {
        format!("acct/{uid}/username")
    }

    /// 记录某个本地账号的展示名，供切换账号列表使用。
    ///
    /// 写在**全局**账号树而不是该账号自己的库里：列表要在当前账号的上下文中渲染
    /// 所有账号，而每个账号的资料只存在自己的库里，跨账号读不到——不冗余这一份，
    /// 列表就只能显示 uid。空串按「没有」处理，不覆盖已有值为空。
    fn k_acct_login_mode(uid: &str) -> String {
        format!("acct/{uid}/login_mode")
    }

    fn k_acct_login_identifier(uid: &str) -> String {
        format!("acct/{uid}/login_identifier")
    }

    pub fn save_account_display_name(
        &self,
        uid: &str,
        display_name: Option<&str>,
        username: Option<&str>,
        login_mode: Option<&str>,
        login_identifier: Option<&str>,
    ) -> Result<()> {
        let global_db = self.open_global_db()?;
        let accounts = global_db
            .open_tree(GLOBAL_TREE_ACCOUNTS)
            .map_err(|e| Error::Storage(format!("open accounts tree: {e}")))?;
        for (key, value) in [
            (Self::k_acct_display_name(uid), display_name),
            (Self::k_acct_username(uid), username),
            (Self::k_acct_login_mode(uid), login_mode),
            (Self::k_acct_login_identifier(uid), login_identifier),
        ] {
            let trimmed = value.map(str::trim).filter(|v| !v.is_empty());
            if let Some(v) = trimmed {
                let previous = accounts
                    .get(key.as_bytes())
                    .map_err(|e| Error::Storage(format!("read account display field: {e}")))?;
                if previous.as_deref() == Some(v.as_bytes()) {
                    continue;
                }
                accounts
                    .insert(key.as_bytes(), v.as_bytes())
                    .map_err(|e| Error::Storage(format!("write account display name: {e}")))?;
            }
        }
        Ok(())
    }

    /// 读账号的 bootstrap 水位——**不经过 session 快照**。
    ///
    /// 这个标志单独存在账号 META 树里，退出登录（[`Self::clear_session`]）只删凭证、
    /// 从不删它。但它此前唯一的对外读法是 `load_session()?.bootstrap_completed`，
    /// 而那个快照要求 access_token 还在——于是退出登录之后，盘上仍然存在的水位就
    /// 再也读不出来，同一个账号重新登录一律 `unwrap_or(false)`，把整份完好的本地库
    /// 当成没同步过重跑一遍全量，用户盯着「数据初始化中」十几秒。
    ///
    /// 退出登录不是注销账号。真要清数据走 `wipe_user_full`。
    pub fn load_bootstrap_completed(&self, uid: &str) -> Result<bool> {
        let meta = self.account_tree(uid, ACCOUNT_TREE_META)?;
        if let Some(v) = meta
            .get(K_BOOTSTRAP_COMPLETED)
            .map_err(|e| Error::Storage(format!("load bootstrap completed: {e}")))?
        {
            return Ok(i32_from_be_slice(v.as_ref())? != 0);
        }
        Ok(self
            .load_legacy_session(uid)?
            .map(|s| s.bootstrap_completed)
            .unwrap_or(false))
    }

    fn get_or_create_master_key(&self, uid: &str, install: &InstallState) -> Result<[u8; 32]> {
        let wrap = self.account_tree(uid, ACCOUNT_TREE_WRAP)?;
        let wrapped = wrap
            .get(K_MASTER_KEY_WRAPPED)
            .map_err(|e| Error::Storage(format!("load wrapped master key: {e}")))?;
        let nonce = wrap
            .get(K_MASTER_KEY_NONCE)
            .map_err(|e| Error::Storage(format!("load wrapped master key nonce: {e}")))?;
        if let (Some(wrapped), Some(nonce)) = (wrapped, nonce) {
            return self.unwrap_master_key(uid, install, wrapped.as_ref(), nonce.as_ref());
        }
        let mut master_key = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut master_key);
        let wrap_key = derive_wrap_key(install, uid)?;
        let cipher = Aes256Gcm::new_from_slice(&wrap_key)
            .map_err(|e| Error::Storage(format!("init wrap cipher: {e}")))?;
        let mut nonce = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce);
        let aad = wrap_aad(uid);
        let wrapped = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &master_key,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|e| Error::Storage(format!("wrap master key: {e}")))?;
        wrap.insert(K_MASTER_KEY_WRAPPED, wrapped)
            .map_err(|e| Error::Storage(format!("save wrapped master key: {e}")))?;
        wrap.insert(K_MASTER_KEY_NONCE, nonce.as_slice())
            .map_err(|e| Error::Storage(format!("save wrapped master key nonce: {e}")))?;
        Ok(master_key)
    }

    fn unwrap_master_key(
        &self,
        uid: &str,
        install: &InstallState,
        wrapped: &[u8],
        nonce: &[u8],
    ) -> Result<[u8; 32]> {
        if nonce.len() != 12 {
            return Err(Error::Storage(
                "invalid wrapped master key nonce length, expect 12 bytes".to_string(),
            ));
        }
        let wrap_key = derive_wrap_key(install, uid)?;
        let cipher = Aes256Gcm::new_from_slice(&wrap_key)
            .map_err(|e| Error::Storage(format!("init unwrap cipher: {e}")))?;
        let aad = wrap_aad(uid);
        let plain = cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: wrapped,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|e| Error::Storage(format!("unwrap master key: {e}")))?;
        plain.as_slice().try_into().map_err(|_| {
            Error::Storage("invalid master key length after unwrap, expect 32 bytes".to_string())
        })
    }

    fn load_master_key(&self, uid: &str) -> Result<[u8; 32]> {
        let install = self.get_install_state()?;
        let wrap = self.account_tree(uid, ACCOUNT_TREE_WRAP)?;
        let wrapped = wrap
            .get(K_MASTER_KEY_WRAPPED)
            .map_err(|e| Error::Storage(format!("load wrapped master key: {e}")))?
            .ok_or_else(|| Error::Storage("master key not initialized".to_string()))?;
        let nonce = wrap
            .get(K_MASTER_KEY_NONCE)
            .map_err(|e| Error::Storage(format!("load wrapped master key nonce: {e}")))?
            .ok_or_else(|| Error::Storage("master key nonce not initialized".to_string()))?;
        self.unwrap_master_key(uid, &install, wrapped.as_ref(), nonce.as_ref())
    }

    fn encrypt_user_blob(
        &self,
        uid: &str,
        purpose: &str,
        master_key: &[u8; 32],
        plain: &[u8],
    ) -> Result<EncryptedBlob> {
        let cipher = Aes256Gcm::new_from_slice(master_key)
            .map_err(|e| Error::Storage(format!("init token cipher: {e}")))?;
        let mut nonce = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce);
        let aad = token_aad(uid, purpose);
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plain,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|e| Error::Storage(format!("encrypt {purpose}: {e}")))?;
        Ok(EncryptedBlob {
            ciphertext,
            nonce: nonce.to_vec(),
        })
    }

    fn decrypt_user_blob(
        &self,
        uid: &str,
        purpose: &str,
        master_key: &[u8; 32],
        ciphertext: &[u8],
        nonce: &[u8],
    ) -> Result<Vec<u8>> {
        if nonce.len() != 12 {
            return Err(Error::Storage(format!(
                "invalid nonce length for {purpose}, expect 12 bytes"
            )));
        }
        let cipher = Aes256Gcm::new_from_slice(master_key)
            .map_err(|e| Error::Storage(format!("init token decipher: {e}")))?;
        let aad = token_aad(uid, purpose);
        cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|e| Error::Storage(format!("decrypt {purpose}: {e}")))
    }

    fn load_session_from_account(&self, uid: &str) -> Result<Option<SessionSnapshot>> {
        let account_db = self.open_account_db_for(uid, true)?;
        let auth = account_db
            .open_tree(ACCOUNT_TREE_AUTH)
            .map_err(|e| Error::Storage(format!("open auth tree: {e}")))?;
        let profile = account_db
            .open_tree(ACCOUNT_TREE_PROFILE)
            .map_err(|e| Error::Storage(format!("open profile tree: {e}")))?;
        let meta = account_db
            .open_tree(ACCOUNT_TREE_META)
            .map_err(|e| Error::Storage(format!("open meta tree: {e}")))?;
        let token_enc = auth
            .get(K_ACCESS_TOKEN_ENC)
            .map_err(|e| Error::Storage(format!("load access token: {e}")))?;
        let token_nonce = auth
            .get(K_ACCESS_TOKEN_NONCE)
            .map_err(|e| Error::Storage(format!("load access token nonce: {e}")))?;
        let device_id = get_string(&auth, K_DEVICE_ID_CURRENT)?;
        let profile_uid = get_string(&profile, K_UID)?;
        if token_enc.is_none()
            || token_nonce.is_none()
            || device_id.is_none()
            || profile_uid.is_none()
        {
            return Ok(None);
        }
        let master_key = self.load_master_key(uid)?;
        let token_plain = self.decrypt_user_blob(
            uid,
            "access_token",
            &master_key,
            token_enc.as_ref().expect("checked").as_ref(),
            token_nonce.as_ref().expect("checked").as_ref(),
        )?;
        let token = String::from_utf8(token_plain)
            .map_err(|e| Error::Storage(format!("decode access token utf8: {e}")))?;
        let user_id = profile_uid
            .expect("checked")
            .parse::<u64>()
            .map_err(|e| Error::Storage(format!("parse profile uid: {e}")))?;
        let bootstrap_completed = meta
            .get(K_BOOTSTRAP_COMPLETED)
            .map_err(|e| Error::Storage(format!("load bootstrap completed: {e}")))?
            .map(|v| i32_from_be_slice(v.as_ref()))
            .transpose()?
            .unwrap_or(0)
            != 0;
        Ok(Some(SessionSnapshot {
            user_id,
            token,
            device_id: device_id.expect("checked"),
            bootstrap_completed,
        }))
    }

    fn load_legacy_session(&self, uid: &str) -> Result<Option<SessionSnapshot>> {
        let conn = self.conn_for_user(uid)?;
        conn.query_row(
            "SELECT user_id, token, device_id, bootstrap_completed FROM auth_session WHERE id=1",
            [],
            |row| {
                Ok(SessionSnapshot {
                    user_id: row.get::<_, u64>(0)?,
                    token: row.get::<_, String>(1)?,
                    device_id: row.get::<_, String>(2)?,
                    bootstrap_completed: row.get::<_, i64>(3)? != 0,
                })
            },
        )
        .optional()
        .map_err(|e| Error::Storage(format!("load legacy session: {e}")))
    }

    fn clear_legacy_session(&self, uid: &str) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        // A migrated account has no legacy credentials. Avoid acquiring the SQLite
        // write lock for an empty table. Still remove every stale row synchronously.
        let present: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM auth_session)", [], |row| {
                row.get(0)
            })
            .map_err(|e| Error::Storage(format!("check legacy session: {e}")))?;
        if !present {
            return Ok(());
        }
        conn.execute("DELETE FROM auth_session", [])
            .map_err(|e| Error::Storage(format!("clear legacy session: {e}")))?;
        Ok(())
    }

    pub fn list_local_accounts(&self) -> Result<(Option<String>, Vec<LocalAccountEntry>)> {
        let global_db = self.open_global_db()?;
        let accounts = global_db
            .open_tree(GLOBAL_TREE_ACCOUNTS)
            .map_err(|e| Error::Storage(format!("open accounts tree: {e}")))?;
        // R8.7-impl — derive active uid from `current_user_file` (single source
        // of truth), not the legacy `K_ACTIVE_UID` sled key. Reason: only
        // `save_login` writes K_ACTIVE_UID; `set_current_uid` (the dominant
        // boot-restore path) writes only the file. Reading the file aligns
        // `is_active` with whichever account the App last set as current,
        // eliminating the dual-store drift documented in
        // privchat-sdk/docs/ACCOUNT_ACTIVE_AUDIT.md.
        //
        // K_ACTIVE_UID is intentionally left in place (still written by
        // `save_login`, still cleared by `clear_session` / `wipe_user_full`)
        // to keep the patch surface minimal and avoid migration. It is now
        // dead-read; a follow-up cleanup PR can remove it if desired.
        let active_uid = self.load_current_uid()?;
        let mut out = Vec::new();
        for item in accounts.iter() {
            let (k, v) = item.map_err(|e| Error::Storage(format!("iterate accounts: {e}")))?;
            let key = String::from_utf8(k.to_vec())
                .map_err(|e| Error::Storage(format!("decode account key utf8: {e}")))?;
            let Some(uid) = key
                .strip_prefix("acct/")
                .and_then(|s| s.strip_suffix("/last_login_at"))
            else {
                continue;
            };
            let last_login_at = {
                let arr: [u8; 8] = v
                    .as_ref()
                    .try_into()
                    .map_err(|_| Error::Storage("invalid last_login_at bytes".to_string()))?;
                i64::from_be_bytes(arr)
            };
            let created_key = Self::k_acct_created_at(uid);
            let created_at = match accounts
                .get(created_key.as_bytes())
                .map_err(|e| Error::Storage(format!("read account created_at: {e}")))?
            {
                Some(raw) => {
                    let arr: [u8; 8] = raw
                        .as_ref()
                        .try_into()
                        .map_err(|_| Error::Storage("invalid created_at bytes".to_string()))?;
                    i64::from_be_bytes(arr)
                }
                None => last_login_at,
            };
            let read_text = |key: String| -> Result<Option<String>> {
                Ok(accounts
                    .get(key.as_bytes())
                    .map_err(|e| Error::Storage(format!("read account text: {e}")))?
                    .and_then(|raw| String::from_utf8(raw.to_vec()).ok())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()))
            };
            out.push(LocalAccountEntry {
                uid: uid.to_string(),
                created_at,
                last_login_at,
                display_name: read_text(Self::k_acct_display_name(uid))?,
                username: read_text(Self::k_acct_username(uid))?,
                login_mode: read_text(Self::k_acct_login_mode(uid))?,
                login_identifier: read_text(Self::k_acct_login_identifier(uid))?,
            });
        }
        out.sort_by(|a, b| {
            b.last_login_at
                .cmp(&a.last_login_at)
                .then_with(|| a.uid.cmp(&b.uid))
        });
        Ok((active_uid, out))
    }

    pub fn flush_user(&self, uid: &str) -> Result<()> {
        let account_db = self.open_account_db(uid)?;
        account_db
            .flush()
            .map_err(|e| Error::Storage(format!("flush account db: {e}")))?;
        let global_db = self.open_global_db()?;
        global_db
            .flush()
            .map_err(|e| Error::Storage(format!("flush global db: {e}")))?;
        Ok(())
    }

    pub fn create_local_message(
        &self,
        uid: &str,
        input: &NewMessage,
        local_message_id: u64,
    ) -> Result<u64> {
        let conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        conn.execute(
            // 🔴 pts 在建行时就填「本会话当前的 pts 水位」（SDK_ENTITY_MODEL_SPEC §2.6.2）。
            //
            // 未确认的消息本来没有 pts。留 0 的话它在 pts 排序里永远是最小值，会窜到
            // 会话顶端；旧版为了躲这一点把「未确认」整组压到列表末尾，于是**早上发失败
            // 的消息会排在晚上收到的消息后面**——位置由「确认与否」决定，而不是由它发生
            // 的时刻决定。
            //
            // 填成建行那一刻的水位，它就锚在「当时已有的最后一条」之后：早上失败的留在
            // 早上，刚发出的因为水位最高自然落在末尾。两种表现都不用特判，也不依赖时钟
            // （时钟倒退/乱序到达的防护仍由 pts 主序提供，见 display-order fixture）。
            "INSERT INTO message (
                server_message_id, channel_id, channel_type, from_uid, type, content,
                status, created_at, updated_at, searchable_word, local_message_id, setting, extra,
                mime_type, media_downloaded, thumb_status, pts
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                       COALESCE((SELECT MAX(pts) FROM message
                                  WHERE channel_id = ?2 AND channel_type = ?3), 0))",
            params![
                Option::<i64>::None,
                input.channel_id as i64,
                input.channel_type,
                input.from_uid as i64,
                input.message_type,
                input.content,
                0_i32,
                now_ms,
                now_ms,
                searchable_word_gate(input.message_type, &input.searchable_word),
                local_message_id as i64,
                input.setting,
                input.extra,
                input.mime_type,
                input.media_downloaded as i32,
                input.thumb_status,
            ],
        )
        .map_err(|e| Error::Storage(format!("insert message: {e}")))?;
        Ok(conn.last_insert_rowid() as u64)
    }

    /// 建消息 + 入队出站命令，**一个事务**（MESSAGE_SPEC §8.2 / SYNC_SPEC §3.3）。
    ///
    /// 分两步做的话，第二步失败就留下一条「幽灵消息」：UI 上永远显示发送中，
    /// 却没有任何命令负责把它发出去。事务要么两者都有，要么什么都没有——调用方
    /// 拿到错误即可，界面上不会出现这条消息。
    ///
    /// 返回 `message.id`。
    pub fn create_local_message_queued(
        &self,
        uid: &str,
        input: &NewMessage,
        local_message_id: u64,
        command_type: &str,
        payload: &[u8],
        route_key: Option<&str>,
    ) -> Result<u64> {
        if local_message_id == 0 {
            return Err(Error::MissingLocalMessageId { message_id: 0 });
        }
        let mut conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("create+enqueue begin tx: {e}")))?;
        tx.execute(
            // 🔴 pts 在建行时就填「本会话当前的 pts 水位」（SDK_ENTITY_MODEL_SPEC §2.6.2）。
            //
            // 未确认的消息本来没有 pts。留 0 的话它在 pts 排序里永远是最小值，会窜到
            // 会话顶端；旧版为了躲这一点把「未确认」整组压到列表末尾，于是**早上发失败
            // 的消息会排在晚上收到的消息后面**——位置由「确认与否」决定，而不是由它发生
            // 的时刻决定。
            //
            // 填成建行那一刻的水位，它就锚在「当时已有的最后一条」之后：早上失败的留在
            // 早上，刚发出的因为水位最高自然落在末尾。两种表现都不用特判，也不依赖时钟
            // （时钟倒退/乱序到达的防护仍由 pts 主序提供，见 display-order fixture）。
            "INSERT INTO message (
                server_message_id, channel_id, channel_type, from_uid, type, content,
                status, created_at, updated_at, searchable_word, local_message_id, setting, extra,
                mime_type, media_downloaded, thumb_status, pts
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                       COALESCE((SELECT MAX(pts) FROM message
                                  WHERE channel_id = ?2 AND channel_type = ?3), 0))",
            params![
                Option::<i64>::None,
                input.channel_id as i64,
                input.channel_type,
                input.from_uid as i64,
                input.message_type,
                input.content,
                // 直接就是「发送中」：命令在同一事务里落库，这个状态从第一刻起
                // 就是真的。
                1_i32,
                now_ms,
                now_ms,
                searchable_word_gate(input.message_type, &input.searchable_word),
                local_message_id as i64,
                input.setting,
                input.extra,
                input.mime_type,
                input.media_downloaded as i32,
                input.thumb_status,
            ],
        )
        .map_err(|e| Error::Storage(format!("create+enqueue insert message: {e}")))?;
        let message_id = tx.last_insert_rowid() as u64;
        tx.execute(
            "INSERT INTO outbox
                 (command_id, command_type, message_id, channel_id, payload, route_key,
                  status, retry_count, next_attempt_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', 0, 0, ?7, ?7)",
            params![
                format!("msg:{local_message_id}"),
                command_type,
                message_id as i64,
                input.channel_id as i64,
                payload,
                route_key,
                now_ms
            ],
        )
        .map_err(|e| Error::Storage(format!("create+enqueue insert command: {e}")))?;
        tx.commit()
            .map_err(|e| Error::Storage(format!("create+enqueue commit: {e}")))?;
        Ok(message_id)
    }

    pub fn upsert_remote_message_with_result(
        &self,
        uid: &str,
        input: &UpsertRemoteMessageInput,
    ) -> Result<UpsertRemoteMessageResult> {
        if input.server_message_id == 0 {
            return Err(Error::InvalidState(
                "server_message_id is required".to_string(),
            ));
        }
        let conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let current_uid = uid.parse::<u64>().ok();
        let from_self = current_uid
            .map(|current| current == input.from_uid)
            .unwrap_or(false);
        let existed: Option<(i64, i64, i64)> = conn
            .query_row(
                "SELECT id, COALESCE(order_seq, 0), COALESCE(pts, 0)
                 FROM message WHERE server_message_id = ?1 LIMIT 1",
                params![input.server_message_id as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("query remote message: {e}")))?;
        let existed_by_local: Option<(i64, i64, i64)> = if from_self && input.local_message_id > 0 {
            conn.query_row(
                "SELECT id, COALESCE(order_seq, 0), COALESCE(pts, 0)
                 FROM message WHERE from_uid = ?1 AND local_message_id = ?2 LIMIT 1",
                params![input.from_uid as i64, input.local_message_id as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("query local message by local_message_id: {e}")))?
        } else {
            None
        };

        let update_row = |conn: &Connection, row_id: i64| -> Result<()> {
            conn.execute(
                "UPDATE message
                 SET channel_id = ?1, channel_type = ?2, timestamp = ?3, from_uid = ?4,
                     type = ?5, content = ?6, status = ?7, updated_at = ?8, searchable_word = ?9,
                     local_message_id = ?10, setting = ?11, extra = ?12, pts = ?13, order_seq = ?14,
                     server_message_id = ?15,
                     -- 一条消息的发送时间在服务端是**不变量**,所以这里唯一合法的
                     -- 分歧来源是精度:push 只能给到秒(u32 秒),history/sync 给毫秒。
                     -- 规则按精度定,不按到达顺序:
                     --   * 本地还没有值 → 采用新值;
                     --   * 新值是秒精度而本地已有毫秒 → 保留本地(低精度不覆盖高精度);
                     --   * 其余 → 采用新值。
                     -- 「跨秒就让最后到达者覆盖」是错的:最后到达恰恰是最没有权威性
                     -- 的属性;真要改一条已确认消息的时间,只能走显式的定向 repair。
                     -- 按**存下来的精度**合并，不猜数值形状（见 migration
                     -- V20260728110000）。低精度永不覆盖高精度；同精度但值不同
                     -- 说明某一端数据坏了，普通 replay 不覆盖，只保留先到的。
                     created_at = CASE
                         WHEN created_at <= 0 THEN ?18
                         WHEN ?19 = 1 AND created_at_precision = 0 THEN ?18
                         ELSE created_at
                     END,
                     created_at_precision = CASE
                         WHEN created_at <= 0 THEN ?19
                         WHEN ?19 = 1 AND created_at_precision = 0 THEN 1
                         ELSE created_at_precision
                     END,
                     mime_type = COALESCE(?17, mime_type)
                 WHERE id = ?16",
                params![
                    input.channel_id as i64,
                    input.channel_type,
                    input.timestamp,
                    input.from_uid as i64,
                    input.message_type,
                    input.content,
                    input.status,
                    now_ms,
                    searchable_word_gate(input.message_type, &input.searchable_word),
                    input.local_message_id as i64,
                    input.setting,
                    input.extra,
                    input.pts,
                    input.order_seq,
                    input.server_message_id as i64,
                    row_id,
                    input.mime_type,
                    // Same rule on the update path: a row first seen through a
                    // push and re-seen through history must end up holding the
                    // send time, not whichever arrival happened to write last.
                    Self::sent_at_ms(input.timestamp, now_ms),
                    // 1 = 毫秒精度,0 = 秒精度(只可能来自 push)。**由来源适配器给**,
                    // 不看数值量级:adapter 已经把秒乘成毫秒了,再看量级只会一律判成
                    // 毫秒,精度信息就丢了——那正是「history 的 .317 被后到的 push
                    // 改回 .000」能复活的路径。
                    i32::from(matches!(
                        input.timestamp_precision,
                        crate::canonical_inbound::TimePrecision::Milliseconds
                    )),
                ],
            )
            .map_err(|e| Error::Storage(format!("update remote message: {e}")))?;
            // 已存在的行同样要吃下撤回标记：先收到普通推送、之后才回填到这条已被撤回
            // 的消息，是完全正常的顺序。放在闭包里，所有 update 路径共用一处。
            Self::apply_remote_revoke_flag(conn, row_id as u64, input)?;
            Ok(())
        };

        if let Some((row_id, current_order_seq, current_pts)) = existed {
            // Guard against out-of-order replay regressing a newer row.
            if input.order_seq < current_order_seq
                || (input.order_seq == current_order_seq && input.pts < current_pts)
            {
                return Ok(UpsertRemoteMessageResult {
                    message_id: row_id as u64,
                    inserted_new: false,
                });
            }
            if let Some((local_row_id, _, _)) = existed_by_local {
                if local_row_id != row_id {
                    // Keep the local row as canonical when local_message_id matches self-send.
                    conn.execute("DELETE FROM message WHERE id = ?1", params![row_id])
                        .map_err(|e| {
                            Error::Storage(format!("delete duplicate remote message: {e}"))
                        })?;
                    update_row(&conn, local_row_id)?;
                    return Ok(UpsertRemoteMessageResult {
                        message_id: local_row_id as u64,
                        inserted_new: false,
                    });
                }
            }
            update_row(&conn, row_id)?;
            return Ok(UpsertRemoteMessageResult {
                message_id: row_id as u64,
                inserted_new: false,
            });
        }

        if let Some((row_id, current_order_seq, current_pts)) = existed_by_local {
            if input.order_seq < current_order_seq
                || (input.order_seq == current_order_seq && input.pts < current_pts)
            {
                return Ok(UpsertRemoteMessageResult {
                    message_id: row_id as u64,
                    inserted_new: false,
                });
            }
            update_row(&conn, row_id)?;
            return Ok(UpsertRemoteMessageResult {
                message_id: row_id as u64,
                inserted_new: false,
            });
        }

        conn.execute(
            "INSERT INTO message (
                server_message_id, pts, channel_id, channel_type, timestamp, from_uid, type,
                content, status, created_at, updated_at, searchable_word, local_message_id,
                setting, order_seq, extra, mime_type, created_at_precision
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?17, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?18)",
            params![
                input.server_message_id as i64,
                input.pts,
                input.channel_id as i64,
                input.channel_type,
                input.timestamp,
                input.from_uid as i64,
                input.message_type,
                input.content,
                input.status,
                now_ms,
                searchable_word_gate(input.message_type, &input.searchable_word),
                input.local_message_id as i64,
                input.setting,
                input.order_seq,
                input.extra,
                input.mime_type,
                // created_at is WHEN THE MESSAGE WAS SENT, not when this device
                // stored it. Writing `now` here silently replaced every
                // backfilled message's real time with the moment of the
                // backfill: a conversation paged in today came back stamped
                // today, and since that is the field the clients read, display
                // and order by, a month of history collapsed onto one minute
                // and landed after messages that are genuinely newer.
                // `updated_at` stays local — that one really is about this row.
                Self::sent_at_ms(input.timestamp, now_ms),
                i32::from(matches!(
                    input.timestamp_precision,
                    crate::canonical_inbound::TimePrecision::Milliseconds
                )),
            ],
        )
        .map_err(|e| Error::Storage(format!("insert remote message: {e}")))?;
        let message_id = conn.last_insert_rowid() as u64;
        Self::apply_remote_revoke_flag(&conn, message_id, input)?;
        Ok(UpsertRemoteMessageResult {
            message_id,
            inserted_new: true,
        })
    }

    /// 把远端说的「这条已撤回」落到 `message_extra.revoke`。
    ///
    /// 撤回状态不在 `message` 表上，而历史回填只写 `message`——于是撤回的消息在本地是
    /// 「未撤回 + 空内容」，聊天页画出一个只有时间的空气泡，会话列表预览也是空的。
    ///
    /// **只写不清**：撤回是单向的，本地已经标了撤回就不许被一次回填翻回去
    /// （回填响应比本地 revoke 推送旧是完全正常的顺序）。
    fn apply_remote_revoke_flag(
        conn: &rusqlite::Connection,
        message_id: u64,
        input: &UpsertRemoteMessageInput,
    ) -> Result<()> {
        if !input.revoked {
            return Ok(());
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO message_extra (
                message_id, channel_id, channel_type, revoke, extra_version
            ) VALUES (?1, ?2, ?3, 1, ?4)
            ON CONFLICT(message_id) DO UPDATE SET
                revoke=1,
                extra_version=MAX(message_extra.extra_version, excluded.extra_version)",
            params![
                message_id as i64,
                input.channel_id as i64,
                input.channel_type,
                now_ms,
            ],
        )
        .map_err(|e| Error::Storage(format!("mark remote message revoked: {e}")))?;
        Ok(())
    }

    /// Batch upsert remote messages within a single SQLite transaction.
    ///
    /// Each message is processed with the same dedup logic as `upsert_remote_message`,
    /// but all writes share a single fsync (transaction commit). This provides 5-10x
    /// throughput improvement during sync.
    ///
    /// On transaction failure: rolls back the batch and retries each item individually.
    /// Returns a Vec of (index, Result<u64>) so callers can map results back.
    pub fn batch_upsert_remote_messages(
        &self,
        uid: &str,
        inputs: &[UpsertRemoteMessageInput],
    ) -> Vec<Result<UpsertRemoteMessageResult>> {
        if inputs.is_empty() {
            return vec![];
        }
        // Try batch within a single transaction first
        match self.batch_upsert_inner(uid, inputs) {
            Ok(results) => results,
            Err(_) => {
                // Transaction failed — fallback to individual upserts
                inputs
                    .iter()
                    .map(|input| self.upsert_remote_message_with_result(uid, input))
                    .collect()
            }
        }
    }

    /// Apply a received timeline row and advance the visible channel together.
    /// Publish peer hydration work only after the transaction succeeds.
    #[cfg(test)]
    fn apply_timeline_message(
        &self, uid: &str, input: &UpsertRemoteMessageInput, may_bump: bool,
    ) -> Result<TimelineApply> {
        Ok(self.apply_timeline_batch(uid, &[(input.clone(), may_bump)])?.remove(0))
    }

    pub(crate) fn apply_timeline_batch(
        &self, uid: &str, rows: &[(UpsertRemoteMessageInput, bool)],
    ) -> Result<Vec<TimelineApply>> {
        self.apply_timeline_with_receipts(uid, rows, &[]).map(|(messages, _)| messages)
    }

    pub(crate) fn apply_timeline_with_receipts(
        &self, uid: &str, rows: &[(UpsertRemoteMessageInput, bool)], receipts: &[(u64, u64)],
    ) -> Result<(Vec<TimelineApply>, Vec<Option<u64>>)> {
        if rows.is_empty() || rows.len() + receipts.len() > crate::timeline_batch::LIMIT {
            return Err(Error::InvalidState("invalid timeline batch size".into()));
        }
        let mut conn = self.conn_for_user(uid)?;
        let tx = conn.transaction()
            .map_err(|e| Error::Storage(format!("begin timeline apply: {e}")))?;
        let current = uid.parse::<u64>().ok();
        let mut results = Vec::with_capacity(rows.len());
        let first = &rows[0].0;
        let same_channel = rows.len() > 1 && rows.iter().all(|(input, _)| {
            input.pts > 0 && input.channel_id == first.channel_id && input.channel_type == first.channel_type
        });
        let mut batch_cursor: Option<i64> = None;
        let mut bumps = 0_i64;
        for (index, (input, may_bump)) in rows.iter().enumerate() {
            let now = chrono::Utc::now().timestamp_millis();
            let message = Self::upsert_one_in_tx(&tx, input, now, current)?;
            let channel = input.channel_id as i64;
            let kind = input.channel_type;
            // The first upsert takes the write lock. Nothing in this transaction
            // changes keep_pts. Missing channels and tombstones still need per-row
            // projection for placeholder creation, revival and peer hydration.
            if same_channel && index == 0 {
                batch_cursor = Self::timeline_statement(&tx,
                    "SELECT COALESCE(e.keep_pts,0) FROM channel c
                     LEFT JOIN channel_extra e USING(channel_id,channel_type)
                     WHERE c.channel_id=?1 AND c.channel_type=?2 AND COALESCE(c.is_deleted,0)=0")?
                    .query_row(params![channel, kind], |r| r.get(0)).optional()
                    .map_err(|e| Error::Storage(format!("timeline batch cursor: {e}")))?;
            }
            let incoming = *may_bump && message.inserted_new && current != Some(input.from_uid);
            let hydrate_peer = if let Some(keep) = batch_cursor {
                bumps += i64::from(incoming && input.pts > keep);
                // A fresh insert above the cursor guarantees the indexed winner
                // is above it too. Updates and replays lack that guarantee.
                let defer = keep == 0 || (message.inserted_new && input.pts > keep);
                if defer && index + 1 < rows.len() {
                    None
                } else {
                    Self::project_timeline_row(&tx, current, input, message.message_id, now,
                        Some(keep), std::mem::take(&mut bumps))?
                }
            } else {
                let keep: Option<i64> = Self::timeline_statement(&tx,
                    "SELECT keep_pts FROM channel_extra WHERE channel_id=?1 AND channel_type=?2")?
                    .query_row(params![channel, kind], |r| r.get(0)).optional()
                    .map_err(|e| Error::Storage(format!("timeline cursor: {e}")))?;
                let bump = incoming && keep.is_none_or(|pts| input.pts > pts);
                Self::project_timeline_row(&tx, current, input, message.message_id, now, keep, i64::from(bump))?
            };
            results.push(TimelineApply { message, hydrate_peer });
        }
        let mut delivered = Vec::with_capacity(receipts.len());
        for &(id, at) in receipts {
            delivered.push(Self::mark_delivery_row(&tx, id, at)?);
        }
        tx.commit().map_err(|e| Error::Storage(format!("commit timeline apply: {e}")))?;
        Ok((results, delivered))
    }

    // Cache SQL per account connection. Each call still binds its own inputs
    // and participates in the caller's transaction, including rollback.
    fn timeline_statement<'a>(
        conn: &'a Connection,
        sql: &'static str,
    ) -> Result<rusqlite::CachedStatement<'a>> {
        conn.prepare_cached(sql)
            .map_err(|e| Error::Storage(format!("prepare timeline statement: {e}")))
    }

    fn project_timeline_row(
        tx: &rusqlite::Transaction<'_>, current: Option<u64>,
        input: &UpsertRemoteMessageInput, message_id: u64, now: i64,
        keep: Option<i64>, bump: i64,
    ) -> Result<Option<u64>> {
        let channel = input.channel_id as i64;
        let kind = input.channel_type;
        // Select the same indexed timeline head as get_channel_by_id. Neither
        // a replay nor an older arrival may replace a newer local preview.
        // Leave entity version, peer identity and user preferences untouched.
        let project = || Self::timeline_statement(tx,
            "UPDATE channel SET
               (last_local_message_id,last_msg_timestamp,last_msg_content,unread_count) = (
                 SELECT m.id,m.created_at,COALESCE(m.content,''),
                        CASE WHEN m.pts > 0 AND m.pts <= ?3 THEN 0
                             -- Login pushes from the system account can overlap an already
                             -- counted channel snapshot. Bound only the new increment, never
                             -- reduce a snapshot when the local timeline is still partial.
                             WHEN ?4 > 0 AND ?2 = ?6 AND m.from_uid = ?7 AND m.pts > 0
                               THEN MIN(2147483647, MAX(COALESCE(channel.unread_count,0),
                                    MIN(m.pts - MAX(0,COALESCE(?3,0)),
                                        MAX(0,COALESCE(channel.unread_count,0)) + ?4)))
                             ELSE MIN(2147483647, MAX(0,COALESCE(channel.unread_count,0)) + ?4) END
                 FROM message m WHERE m.channel_id=?1 AND m.channel_type=?2
                 ORDER BY COALESCE(m.pts,0) DESC,
                          CASE WHEN COALESCE(m.server_message_id,0)<=0 THEN 1 ELSE 0 END DESC,
                          COALESCE(m.server_message_id,0) DESC, m.id DESC LIMIT 1
               ), updated_at=?5
             WHERE channel_id=?1 AND channel_type=?2 AND COALESCE(is_deleted,0)=0")?
            .execute(params![channel, kind, keep, bump, now,
                crate::ChannelType::Direct.as_wire() as i32, crate::SYSTEM_ACCOUNT_UID as i64]).map_err(|e| Error::Storage(format!("timeline preview: {e}")));
        let mut hydrate_peer = None;
        if project()? == 0 {
            let peer = (kind == crate::ChannelType::Direct.as_wire() as i32
                && input.from_uid != 0 && current != Some(input.from_uid)
                && input.from_uid != crate::SYSTEM_ACCOUNT_UID).then_some(input.from_uid);
            // A local placeholder has version zero. Never revive a newer
            // tombstone or allow an old replay to move its timestamp back.
            let created = Self::timeline_statement(tx,
                "INSERT INTO channel(channel_id,channel_type,channel_name,channel_remark,avatar,
                    unread_count,top,mute,version,updated_at,created_at,peer_user_id)
                 VALUES (?1,?2,'','','',0,0,0,0,?3,?3,?4)
                 ON CONFLICT(channel_id) DO UPDATE SET is_deleted=0,unread_count=0,
                    peer_user_id=COALESCE(channel.peer_user_id,excluded.peer_user_id)
                 WHERE channel.channel_type=?2 AND channel.is_deleted=1 AND channel.version=0
                   AND (SELECT created_at FROM message WHERE id=?5)>IFNULL(channel.last_msg_timestamp,0)")?
                .execute(params![channel, kind, now, peer, message_id]).map_err(|e| Error::Storage(format!("timeline channel: {e}")))?;
            if created != 0 {
                if project()? != 1 {
                    return Err(Error::Storage("missing timeline channel after insert".into()));
                }
                hydrate_peer = peer;
            }
        }
        Ok(hydrate_peer)
    }

    fn batch_upsert_inner(
        &self,
        uid: &str,
        inputs: &[UpsertRemoteMessageInput],
    ) -> std::result::Result<Vec<Result<UpsertRemoteMessageResult>>, Error> {
        let mut conn = self.conn_for_user(uid)?;
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("begin batch tx: {e}")))?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let current_uid = uid.parse::<u64>().ok();

        let mut results = Vec::with_capacity(inputs.len());
        for input in inputs {
            let r = Self::upsert_one_in_tx(&tx, input, now_ms, current_uid);
            results.push(r);
        }

        tx.commit()
            .map_err(|e| Error::Storage(format!("commit batch tx: {e}")))?;
        Ok(results)
    }

    fn upsert_one_in_tx(
        tx: &rusqlite::Transaction<'_>,
        input: &UpsertRemoteMessageInput,
        now_ms: i64,
        current_uid: Option<u64>,
    ) -> Result<UpsertRemoteMessageResult> {
        if input.server_message_id == 0 {
            return Err(Error::InvalidState(
                "server_message_id is required".to_string(),
            ));
        }
        let from_self = current_uid
            .map(|current| current == input.from_uid)
            .unwrap_or(false);

        let existed: Option<(i64, i64, i64)> = Self::timeline_statement(tx,
                "SELECT id, COALESCE(order_seq, 0), COALESCE(pts, 0)
                 FROM message WHERE server_message_id = ?1 LIMIT 1")?
                .query_row(params![input.server_message_id as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("query remote message: {e}")))?;

        let existed_by_local: Option<(i64, i64, i64)> = if from_self && input.local_message_id > 0 {
            Self::timeline_statement(tx,
                "SELECT id, COALESCE(order_seq, 0), COALESCE(pts, 0)
                 FROM message WHERE from_uid = ?1 AND local_message_id = ?2 LIMIT 1")?
                .query_row(params![input.from_uid as i64, input.local_message_id as i64],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("query local message by local_message_id: {e}")))?
        } else {
            None
        };

        let update_row = |row_id: i64| -> Result<()> {
            Self::timeline_statement(tx,
                "UPDATE message
                 SET channel_id = ?1, channel_type = ?2, timestamp = ?3, from_uid = ?4,
                     type = ?5, content = ?6, status = ?7, updated_at = ?8, searchable_word = ?9,
                     local_message_id = ?10, setting = ?11, extra = ?12, pts = ?13, order_seq = ?14,
                     server_message_id = ?15,
                     -- 一条消息的发送时间在服务端是**不变量**,所以这里唯一合法的
                     -- 分歧来源是精度:push 只能给到秒(u32 秒),history/sync 给毫秒。
                     -- 规则按精度定,不按到达顺序:
                     --   * 本地还没有值 → 采用新值;
                     --   * 新值是秒精度而本地已有毫秒 → 保留本地(低精度不覆盖高精度);
                     --   * 其余 → 采用新值。
                     -- 「跨秒就让最后到达者覆盖」是错的:最后到达恰恰是最没有权威性
                     -- 的属性;真要改一条已确认消息的时间,只能走显式的定向 repair。
                     -- 按**存下来的精度**合并，不猜数值形状（见 migration
                     -- V20260728110000）。低精度永不覆盖高精度；同精度但值不同
                     -- 说明某一端数据坏了，普通 replay 不覆盖，只保留先到的。
                     created_at = CASE
                         WHEN created_at <= 0 THEN ?18
                         WHEN ?19 = 1 AND created_at_precision = 0 THEN ?18
                         ELSE created_at
                     END,
                     created_at_precision = CASE
                         WHEN created_at <= 0 THEN ?19
                         WHEN ?19 = 1 AND created_at_precision = 0 THEN 1
                         ELSE created_at_precision
                     END,
                     mime_type = COALESCE(?17, mime_type)
                 WHERE id = ?16")?
                .execute(params![
                    input.channel_id as i64,
                    input.channel_type,
                    input.timestamp,
                    input.from_uid as i64,
                    input.message_type,
                    input.content,
                    input.status,
                    now_ms,
                    searchable_word_gate(input.message_type, &input.searchable_word),
                    input.local_message_id as i64,
                    input.setting,
                    input.extra,
                    input.pts,
                    input.order_seq,
                    input.server_message_id as i64,
                    row_id,
                    input.mime_type,
                    // Same rule on the update path: a row first seen through a
                    // push and re-seen through history must end up holding the
                    // send time, not whichever arrival happened to write last.
                    Self::sent_at_ms(input.timestamp, now_ms),
                    // 1 = 毫秒精度,0 = 秒精度(只可能来自 push)。**由来源适配器给**,
                    // 不看数值量级:adapter 已经把秒乘成毫秒了,再看量级只会一律判成
                    // 毫秒,精度信息就丢了——那正是「history 的 .317 被后到的 push
                    // 改回 .000」能复活的路径。
                    i32::from(matches!(
                        input.timestamp_precision,
                        crate::canonical_inbound::TimePrecision::Milliseconds
                    )),
                ],
            )
            .map_err(|e| Error::Storage(format!("update remote message: {e}")))?;
            Self::apply_remote_revoke_flag(tx, row_id as u64, input)?;
            Ok(())
        };

        if let Some((row_id, current_order_seq, current_pts)) = existed {
            if input.order_seq < current_order_seq
                || (input.order_seq == current_order_seq && input.pts < current_pts)
            {
                return Ok(UpsertRemoteMessageResult {
                    message_id: row_id as u64,
                    inserted_new: false,
                });
            }
            if let Some((local_row_id, _, _)) = existed_by_local {
                if local_row_id != row_id {
                    tx.execute("DELETE FROM message WHERE id = ?1", params![row_id])
                        .map_err(|e| {
                            Error::Storage(format!("delete duplicate remote message: {e}"))
                        })?;
                    update_row(local_row_id)?;
                    return Ok(UpsertRemoteMessageResult {
                        message_id: local_row_id as u64,
                        inserted_new: false,
                    });
                }
            }
            update_row(row_id)?;
            return Ok(UpsertRemoteMessageResult {
                message_id: row_id as u64,
                inserted_new: false,
            });
        }

        if let Some((row_id, current_order_seq, current_pts)) = existed_by_local {
            if input.order_seq < current_order_seq
                || (input.order_seq == current_order_seq && input.pts < current_pts)
            {
                return Ok(UpsertRemoteMessageResult {
                    message_id: row_id as u64,
                    inserted_new: false,
                });
            }
            update_row(row_id)?;
            return Ok(UpsertRemoteMessageResult {
                message_id: row_id as u64,
                inserted_new: false,
            });
        }

        Self::timeline_statement(tx,
            "INSERT INTO message (
                server_message_id, pts, channel_id, channel_type, timestamp, from_uid, type,
                content, status, created_at, updated_at, searchable_word, local_message_id,
                setting, order_seq, extra, mime_type, created_at_precision
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?17, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?18)")?
            .execute(params![
                input.server_message_id as i64,
                input.pts,
                input.channel_id as i64,
                input.channel_type,
                input.timestamp,
                input.from_uid as i64,
                input.message_type,
                input.content,
                input.status,
                now_ms,
                searchable_word_gate(input.message_type, &input.searchable_word),
                input.local_message_id as i64,
                input.setting,
                input.order_seq,
                input.extra,
                input.mime_type,
                // created_at is WHEN THE MESSAGE WAS SENT, not when this device
                // stored it. Writing `now` here silently replaced every
                // backfilled message's real time with the moment of the
                // backfill: a conversation paged in today came back stamped
                // today, and since that is the field the clients read, display
                // and order by, a month of history collapsed onto one minute
                // and landed after messages that are genuinely newer.
                // `updated_at` stays local — that one really is about this row.
                Self::sent_at_ms(input.timestamp, now_ms),
                i32::from(matches!(
                    input.timestamp_precision,
                    crate::canonical_inbound::TimePrecision::Milliseconds
                )),
            ],
        )
        .map_err(|e| Error::Storage(format!("insert remote message: {e}")))?;
        let message_id = tx.last_insert_rowid() as u64;
        Self::apply_remote_revoke_flag(tx, message_id, input)?;
        Ok(UpsertRemoteMessageResult {
            message_id,
            inserted_new: true,
        })
    }

    pub fn get_message_by_id(&self, uid: &str, message_id: u64) -> Result<Option<StoredMessage>> {
        let conn = self.conn_for_user(uid)?;
        conn.query_row(
            "SELECT
                m.id, m.server_message_id, m.channel_id, m.channel_type, m.from_uid, m.type,
                m.content, m.status, m.created_at, m.updated_at, m.extra, m.local_message_id,
                COALESCE(me.revoke, 0), me.revoker,
                m.mime_type, m.media_downloaded, m.thumb_status,
                COALESCE(me.delivered, 0),
                m.pts
             FROM message m
             LEFT JOIN message_extra me ON me.message_id = m.id
             WHERE m.id = ?1 LIMIT 1",
            params![message_id as i64],
            |row| {
                Ok(StoredMessage {
                    message_id: row.get::<_, i64>(0)? as u64,
                    server_message_id: row.get::<_, Option<i64>>(1)?.map(|v| v as u64),
                    local_message_id: row
                        .get::<_, Option<i64>>(11)?
                        .filter(|&v| v > 0)
                        .map(|v| v as u64),
                    channel_id: row.get::<_, i64>(2)? as u64,
                    channel_type: row.get::<_, i32>(3)?,
                    from_uid: row.get::<_, i64>(4)? as u64,
                    message_type: row.get::<_, i32>(5)?,
                    content: row.get::<_, String>(6)?,
                    status: row.get::<_, i32>(7)?,
                    created_at: row.get::<_, i64>(8)?,
                    updated_at: row.get::<_, i64>(9)?,
                    extra: row.get::<_, String>(10)?,
                    revoked: row.get::<_, i32>(12)? != 0,
                    revoked_by: row.get::<_, Option<i64>>(13)?.map(|v| v as u64),
                    mime_type: row.get::<_, Option<String>>(14)?,
                    media_downloaded: row.get::<_, i32>(15).unwrap_or(0) != 0,
                    thumb_status: row.get::<_, i32>(16).unwrap_or(0),
                    delivered: row.get::<_, i32>(17).unwrap_or(0) != 0,
                    pts: row
                        .get::<_, Option<i64>>(18)?
                        .filter(|&v| v > 0)
                        .map(|v| v as u64),
                })
            },
        )
        .optional()
        .map_err(|e| Error::Storage(format!("get message by id: {e}")))
    }

    pub fn get_message_id_by_server_message_id(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
        server_message_id: u64,
    ) -> Result<Option<u64>> {
        let conn = self.conn_for_user(uid)?;
        conn.query_row(
            "SELECT id FROM message
             WHERE server_message_id = ?1 AND channel_id = ?2 AND channel_type = ?3
             LIMIT 1",
            params![server_message_id as i64, channel_id as i64, channel_type],
            |row| Ok(row.get::<_, i64>(0)? as u64),
        )
        .optional()
        .map_err(|e| Error::Storage(format!("get message id by server_message_id: {e}")))
    }

    pub fn set_message_revoke_by_server_message_id(
        &self,
        uid: &str,
        server_message_id: u64,
        revoked: bool,
        revoker: Option<u64>,
    ) -> Result<Option<StoredMessage>> {
        let conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        if !revoked {
            return Ok(None);
        }
        // 先定位 + 取事实，再改写。原来是「先 UPDATE，再按 server_message_id 回查」，
        // 那样等拿到行时 `type` 已被置 0，分不出这条原本是不是系统消息。
        let message_id: i64 = match conn
            .query_row(
                "SELECT id FROM message WHERE server_message_id = ?1 LIMIT 1",
                params![server_message_id as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("query revoked message by server id: {e}")))?
        {
            Some(v) => v,
            None => return Ok(None),
        };
        let facts = Self::load_revoked_message_facts(&conn, message_id)?;
        // 扣角标只能发生一次，所以要在写 message_extra **之前**取撤回旧值。
        let was_revoked = Self::is_message_already_revoked(&conn, message_id)?;
        let (channel_id, channel_type) = match facts {
            Some(f) => (f.channel_id, f.channel_type),
            None => return Ok(None),
        };
        conn.execute(
            "UPDATE message
             SET type = 0, content = ?1, searchable_word = ?1, updated_at = ?2
             WHERE id = ?3",
            params!["消息已撤回", now_ms, message_id],
        )
        .map_err(|e| Error::Storage(format!("update revoked message by server id: {e}")))?;
        conn.execute(
            "INSERT INTO message_extra (
                message_id, channel_id, channel_type, revoke, revoker, extra_version
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(message_id) DO UPDATE SET
                revoke=excluded.revoke,
                revoker=excluded.revoker,
                extra_version=MAX(message_extra.extra_version, excluded.extra_version)",
            params![
                message_id,
                channel_id,
                channel_type,
                if revoked { 1 } else { 0 },
                revoker.map(|v| v as i64),
                now_ms,
            ],
        )
        .map_err(|e| Error::Storage(format!("set message revoke by server id: {e}")))?;
        if !was_revoked {
            // 撤回的消息不再占未读角标。收口在存储层而不是各个调用点：撤回有三条落地
            // 路径（sync 的 deleted 实体、message_extra 实体、extra 的实时投递），
            // 挂在调用点上迟早漏一条。
            if let Some(facts) = facts.as_ref() {
                let uid_i64 = uid.parse::<i64>().unwrap_or_default();
                Self::discount_unread_for_revoked_message(&conn, uid_i64, facts)?;
            }
        }
        drop(conn);
        self.get_message_by_id(uid, message_id as u64)
    }

    /// message JOIN message_extra 标准 19 列 → StoredMessage（list_messages /
    /// list_messages_around 共用；列序固定，新增查询照此 SELECT 列序）。
    fn stored_message_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMessage> {
        Ok(StoredMessage {
            message_id: row.get::<_, i64>(0)? as u64,
            server_message_id: row.get::<_, Option<i64>>(1)?.map(|v| v as u64),
            local_message_id: row
                .get::<_, Option<i64>>(11)?
                .filter(|&v| v > 0)
                .map(|v| v as u64),
            channel_id: row.get::<_, i64>(2)? as u64,
            channel_type: row.get::<_, i32>(3)?,
            from_uid: row.get::<_, i64>(4)? as u64,
            message_type: row.get::<_, i32>(5)?,
            content: row.get::<_, String>(6)?,
            status: row.get::<_, i32>(7)?,
            created_at: row.get::<_, i64>(8)?,
            updated_at: row.get::<_, i64>(9)?,
            extra: row.get::<_, String>(10)?,
            revoked: row.get::<_, i32>(12)? != 0,
            revoked_by: row.get::<_, Option<i64>>(13)?.map(|v| v as u64),
            mime_type: row.get::<_, Option<String>>(14)?,
            media_downloaded: row.get::<_, i32>(15).unwrap_or(0) != 0,
            thumb_status: row.get::<_, i32>(16).unwrap_or(0),
            delivered: row.get::<_, i32>(17).unwrap_or(0) != 0,
            pts: row
                .get::<_, Option<i64>>(18)?
                .filter(|&v| v > 0)
                .map(|v| v as u64),
        })
    }

    pub fn list_messages(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredMessage>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT
                    m.id, m.server_message_id, m.channel_id, m.channel_type, m.from_uid, m.type,
                    m.content, m.status, m.created_at, m.updated_at, m.extra, m.local_message_id,
                    COALESCE(me.revoke, 0), me.revoker,
                    m.mime_type, m.media_downloaded, m.thumb_status,
                    COALESCE(me.delivered, 0),
                    m.pts
                 FROM message m
                 LEFT JOIN message_extra me ON me.message_id = m.id
                 WHERE m.channel_id = ?1 AND m.channel_type = ?2
                 ORDER BY
                     COALESCE(m.pts, 0) DESC,
                     CASE WHEN COALESCE(m.server_message_id, 0) <= 0 THEN 1 ELSE 0 END DESC,
                     COALESCE(m.server_message_id, 0) DESC,
                     m.id DESC
                 LIMIT ?3 OFFSET ?4",
            )
            .map_err(|e| Error::Storage(format!("prepare list messages: {e}")))?;
        let rows = stmt
            .query_map(
                params![channel_id as i64, channel_type, limit as i64, offset as i64],
                Self::stored_message_from_row,
            )
            .map_err(|e| Error::Storage(format!("query list messages: {e}")))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| Error::Storage(format!("decode list messages row: {e}")))?);
        }
        Ok(out)
    }

    /// 更新消息的缩略图状态：0=missing, 1=ready, 2=failed
    /// 以 anchor（server_message_id）为轴按**显示排序**读取本地上下文窗口
    /// （MESSAGE_HISTORY spec §5/§2.5：around 回填后 UI 从本地重查渲染的原语）。
    /// 返回 [before...(ASC), anchor, after...(ASC)] 拼好的升序窗口；
    /// anchor 本地不存在时返回空（调用方应先经 fetch_messages_around 回填）。
    pub fn list_messages_around(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
        anchor_server_message_id: u64,
        before_limit: usize,
        after_limit: usize,
    ) -> Result<Vec<StoredMessage>> {
        let conn = self.conn_for_user(uid)?;
        // anchor 的排序键（显示排序元组：pts, pending 组, server_message_id, id）
        let anchor_key: Option<(i64, i64, i64, i64)> = conn
            .query_row(
                "SELECT
                    COALESCE(pts, 0),
                    CASE WHEN COALESCE(server_message_id, 0) <= 0 THEN 1 ELSE 0 END,
                    COALESCE(server_message_id, 0), id
                 FROM message
                 WHERE channel_id = ?1 AND channel_type = ?2 AND server_message_id = ?3
                 LIMIT 1",
                params![
                    channel_id as i64,
                    channel_type,
                    anchor_server_message_id as i64
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("around anchor lookup: {e}")))?;
        let Some((a1, a2, a3, a4)) = anchor_key else {
            return Ok(Vec::new());
        };

        // 显示排序键的严格元组比较（SQLite 无原生元组比较，手写嵌套）
        const KEY_LT: &str = "(k1 < ?4 OR (k1 = ?4 AND (k2 < ?5 OR (k2 = ?5 AND (k3 < ?6 OR (k3 = ?6 AND k4 < ?7))))))";
        const KEY_GT: &str = "(k1 > ?4 OR (k1 = ?4 AND (k2 > ?5 OR (k2 = ?5 AND (k3 > ?6 OR (k3 = ?6 AND k4 > ?7))))))";
        let base_select =
            "SELECT m.id, m.server_message_id, m.channel_id, m.channel_type, m.from_uid, m.type,
                    m.content, m.status, m.created_at, m.updated_at, m.extra, m.local_message_id,
                    COALESCE(me.revoke, 0), me.revoker,
                    m.mime_type, m.media_downloaded, m.thumb_status,
                    COALESCE(me.delivered, 0),
                    m.pts,
                    COALESCE(m.pts, 0) AS k1,
                    CASE WHEN COALESCE(m.server_message_id, 0) <= 0 THEN 1 ELSE 0 END AS k2,
                    COALESCE(m.server_message_id, 0) AS k3, m.id AS k4
             FROM message m
             LEFT JOIN message_extra me ON me.message_id = m.id
             WHERE m.channel_id = ?1 AND m.channel_type = ?2 AND ?3 >= 0";

        let read_rows = |sql: &str, limit: usize| -> Result<Vec<StoredMessage>> {
            let mut stmt = conn
                .prepare(sql)
                .map_err(|e| Error::Storage(format!("around prepare: {e}")))?;
            let rows = stmt
                .query_map(
                    params![
                        channel_id as i64,
                        channel_type,
                        0i64,
                        a1,
                        a2,
                        a3,
                        a4,
                        limit as i64
                    ],
                    Self::stored_message_from_row,
                )
                .map_err(|e| Error::Storage(format!("around query: {e}")))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| Error::Storage(format!("around collect: {e}")))?;
            Ok(rows)
        };

        // before：更旧的一段（DESC 取 N 后反转为 ASC）
        let before_sql = format!(
            "SELECT * FROM ({base_select} AND {KEY_LT}
              ORDER BY k1 DESC, k2 DESC, k3 DESC, k4 DESC LIMIT ?8)
             ORDER BY k1 ASC, k2 ASC, k3 ASC, k4 ASC"
        );
        // anchor 本行
        let anchor_sql = format!("{base_select} AND m.server_message_id = ?6 LIMIT ?8");
        // after：更新的一段（ASC 直取）
        let after_sql =
            format!("{base_select} AND {KEY_GT} ORDER BY k1 ASC, k2 ASC, k3 ASC, k4 ASC LIMIT ?8");

        let mut out = read_rows(&before_sql, before_limit)?;
        out.extend(read_rows(&anchor_sql, 1)?);
        out.extend(read_rows(&after_sql, after_limit)?);
        Ok(out)
    }

    /// 更新缩略图状态。返回**是否真的改到了一行**。
    ///
    /// 影响行数不能丢：`WHERE id = ?` 命中零行同样是 `Ok`，把它当成成功就会让调用方
    /// 在什么都没写的情况下发出 `thumbnail_ready`——UI 收到事件去刷新，却什么都没变。
    pub fn update_thumb_status(
        &self,
        uid: &str,
        message_id: u64,
        thumb_status: i32,
    ) -> Result<bool> {
        let conn = self.conn_for_user(uid)?;
        let rows = conn
            .execute(
                "UPDATE message SET thumb_status = ?1, updated_at = ?3 WHERE id = ?2",
                params![
                    thumb_status,
                    message_id as i64,
                    chrono::Utc::now().timestamp_millis()
                ],
            )
            .map_err(|e| Error::Storage(format!("update thumb_status: {e}")))?;
        Ok(rows == 1)
    }

    /// 更新消息的主文件下载状态
    pub fn update_media_downloaded(
        &self,
        uid: &str,
        message_id: u64,
        downloaded: bool,
    ) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "UPDATE message SET media_downloaded = ?1, updated_at = ?3 WHERE id = ?2",
            params![
                downloaded as i32,
                message_id as i64,
                chrono::Utc::now().timestamp_millis()
            ],
        )
        .map_err(|e| Error::Storage(format!("update media_downloaded: {e}")))?;
        Ok(())
    }

    /// 本地发送附件准备完毕：一次性把 content / thumb_status / media_downloaded 写回。
    /// 调用方已经按 `id` 把文件落到规范目录，拿到这个 ack 之后就可以让 UI 刷新气泡。
    pub fn finalize_local_attachment(
        &self,
        uid: &str,
        message_id: u64,
        content: &str,
        thumb_status: i32,
    ) -> Result<(u64, i32)> {
        let conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE message
                SET content = ?1,
                    thumb_status = ?2,
                    media_downloaded = 1,
                    updated_at = ?3
              WHERE id = ?4",
            params![content, thumb_status, now_ms, message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("finalize local attachment: {e}")))?;
        conn.query_row(
            "SELECT channel_id, channel_type FROM message WHERE id = ?1",
            params![message_id as i64],
            |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i32>(1)?)),
        )
        .map_err(|e| Error::Storage(format!("lookup finalized message channel: {e}")))
    }

    /// 附件定稿 + 入队出站命令，**一个事务**。
    ///
    /// 定稿与入队分两步的话，中间失败（或进程被杀）就留下一条已完成、界面上
    /// 也已显示、却没有任何命令负责发送的附件消息。Kotlin 侧的 catch 删除是
    /// 清理手段，不是一致性保证——崩溃时它根本不会执行。
    ///
    /// 返回 `(channel_id, channel_type)`，与 `finalize_local_attachment` 一致。
    pub fn finalize_attachment_and_enqueue(
        &self,
        uid: &str,
        message_id: u64,
        content: &str,
        thumb_status: i32,
        route_key: &str,
        payload: &[u8],
    ) -> Result<(u64, i32)> {
        let mut conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("finalize+enqueue begin tx: {e}")))?;

        let (channel_id, channel_type, snowflake): (u64, i32, i64) = tx
            .query_row(
                "SELECT channel_id, channel_type, local_message_id
                 FROM message WHERE id = ?1",
                params![message_id as i64],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)? as u64,
                        row.get::<_, i32>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .map_err(|e| Error::Storage(format!("finalize+enqueue lookup message: {e}")))?;
        if snowflake <= 0 {
            return Err(Error::MissingLocalMessageId { message_id });
        }

        tx.execute(
            "UPDATE message
                SET content = ?1,
                    thumb_status = ?2,
                    media_downloaded = 1,
                    status = 1,
                    updated_at = ?3
              WHERE id = ?4",
            params![content, thumb_status, now_ms, message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("finalize+enqueue update message: {e}")))?;

        tx.execute(
            "INSERT INTO outbox
                 (command_id, command_type, message_id, channel_id, payload, route_key,
                  status, retry_count, next_attempt_at, created_at, updated_at)
             VALUES (?1, 'attachment', ?2, ?3, ?4, ?5, 'pending', 0, 0, ?6, ?6)
             ON CONFLICT(command_id) DO UPDATE SET
                 payload = excluded.payload,
                 route_key = excluded.route_key,
                 status = 'pending',
                 next_attempt_at = 0,
                 updated_at = excluded.updated_at",
            params![
                format!("msg:{snowflake}"),
                message_id as i64,
                channel_id as i64,
                payload,
                route_key,
                now_ms
            ],
        )
        .map_err(|e| Error::Storage(format!("finalize+enqueue insert command: {e}")))?;

        tx.commit()
            .map_err(|e| Error::Storage(format!("finalize+enqueue commit: {e}")))?;
        Ok((channel_id, channel_type))
    }

    pub fn max_message_pts(&self, uid: &str, channel_id: u64, channel_type: i32) -> Result<u64> {
        let conn = self.conn_for_user(uid)?;
        conn.query_row(
            "SELECT COALESCE(MAX(COALESCE(pts, 0)), 0)
             FROM message
             WHERE channel_id = ?1 AND channel_type = ?2",
            params![channel_id as i64, channel_type],
            |row| Ok(row.get::<_, i64>(0)? as u64),
        )
        .map_err(|e| Error::Storage(format!("query max message pts: {e}")))
    }

    pub fn upsert_channel(&self, uid: &str, input: &UpsertChannelInput) -> Result<()> {
        self.upsert_channel_batch(uid, std::slice::from_ref(input))
    }

    pub fn upsert_channel_batch(&self, uid: &str, rows: &[UpsertChannelInput]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn_for_user(uid)?;
        let tx = conn.transaction()
            .map_err(|e| Error::Storage(format!("begin channel batch: {e}")))?;
        Self::write_channel_rows(&tx, rows)?;
        tx.commit().map_err(|e| Error::Storage(format!("commit channel batch: {e}")))
    }

    fn write_channel_rows(conn: &Connection, rows: &[UpsertChannelInput]) -> Result<()> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut statement = conn.prepare_cached(
            "INSERT INTO channel (
                channel_id, channel_type, channel_name, channel_remark, avatar,
                unread_count, top, mute, last_msg_timestamp, last_local_message_id,
                last_msg_content, version, updated_at, created_at, peer_user_id
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10,
                ?11, ?12, ?13, ?13, ?14
             )
             ON CONFLICT(channel_id) DO UPDATE SET
                channel_type=excluded.channel_type,
                channel_name=excluded.channel_name,
                channel_remark=excluded.channel_remark,
                avatar=excluded.avatar,
                unread_count=excluded.unread_count,
                top=excluded.top,
                mute=excluded.mute,
                last_msg_timestamp=excluded.last_msg_timestamp,
                last_local_message_id=excluded.last_local_message_id,
                last_msg_content=excluded.last_msg_content,
                version=excluded.version,
                updated_at=excluded.updated_at,
                -- 仅 DM 下发 peer_user_id；不要用 NULL（群聊/缺失）覆盖已存好值
                peer_user_id=COALESCE(excluded.peer_user_id, channel.peer_user_id),
                is_deleted=CASE
                    WHEN excluded.last_msg_timestamp > IFNULL(channel.last_msg_timestamp, 0)
                    THEN 0
                    ELSE channel.is_deleted
                END
             WHERE excluded.version >= channel.version"
        ).map_err(|e| Error::Storage(format!("prepare channel upsert: {e}")))?;
        for input in rows {
            statement.execute(params![
                    input.channel_id as i64,
                    input.channel_type,
                    input.channel_name,
                    input.channel_remark,
                    input.avatar,
                    input.unread_count,
                    input.top,
                    input.mute,
                    input.last_msg_timestamp,
                    input.last_local_message_id as i64,
                    input.last_msg_content,
                    input.version,
                    now_ms,
                    input.peer_user_id.map(|v| v as i64)
            ]).map_err(|e| Error::Storage(format!("upsert channel: {e}")))?;
        }
        Ok(())
    }

    // Avoid loading full identity/preview joins for channels that have never
    // existed on this device. Match get_channel_by_id's visibility predicate.
    pub(crate) fn visible_channel_ids(&self, uid: &str, ids: &[u64]) -> Result<HashSet<u64>> {
        let conn = self.conn_for_user(uid)?;
        let mut found = HashSet::new();
        for chunk in ids.chunks(200) {
            let args = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT channel_id FROM channel WHERE COALESCE(is_deleted, 0) = 0 AND channel_id IN ({args})"
            );
            let mut query = conn.prepare_cached(&sql)
                .map_err(|e| Error::Storage(format!("prepare visible channels: {e}")))?;
            let rows = query.query_map(
                rusqlite::params_from_iter(chunk.iter().map(|id| *id as i64)),
                |row| Ok(row.get::<_, i64>(0)? as u64),
            ).map_err(|e| Error::Storage(format!("query visible channels: {e}")))?;
            for row in rows {
                found.insert(row.map_err(|e| Error::Storage(format!("read visible channel: {e}")))?);
            }
        }
        Ok(found)
    }

    pub fn get_channel_by_id(&self, uid: &str, channel_id: u64) -> Result<Option<StoredChannel>> {
        let conn = self.conn_for_user(uid)?;
        // Reuse the preview and identity joins on this user's connection.
        // Only the statement is cached. Every call reads the current rows.
        let mut query = conn.prepare_cached(
            "SELECT
                c.channel_id,
                c.channel_type,
                CASE
                        -- DM 标题：只用真实身份，**任何分支都不回退 uid**
                        -- （spec CLIENT_GLOBAL_STATE_AND_IDENTITY_STORE_SPEC §27.5）。
                        -- 名字拿不到就返回空串，由 UI 显示 typed loading 占位，等 user
                        -- 实体到达后自然刷新——宁可显示「加载中」，也不给用户看一串数字。
                        WHEN c.channel_type = 1 THEN COALESCE(
                            (
                                SELECT COALESCE(
                                    NULLIF(u.alias, ''),
                                    NULLIF(u.nickname, ''),
                                    NULLIF(u.username, '')
                                )
                                FROM (
                                    SELECT COALESCE(
                                        c.peer_user_id,
                                        -- 存量兼容：老版本把对端 uid 写进了 channel_name。
                                        -- 这里只拿它**反推对端身份**去 JOIN，绝不当名字显示。
                                        CASE
                                            WHEN c.channel_name GLOB '[0-9]*' AND c.channel_name <> ''
                                            THEN CAST(c.channel_name AS INTEGER)
                                            ELSE NULL
                                        END
                                    ) AS peer_user_id
                                ) peer
                                LEFT JOIN friend f ON f.user_id = peer.peer_user_id
                                LEFT JOIN \"user\" u ON u.user_id = COALESCE(f.user_id, peer.peer_user_id)
                                WHERE peer.peer_user_id IS NOT NULL
                                LIMIT 1
                            ),
                            CASE
                                WHEN NULLIF(c.channel_name, '') IN ('1', '__system_1__') THEN NULL
                                -- 纯数字的 channel_name 是存量脏数据（老版本写进去的 uid），
                                -- 不是名字。当成「没有名字」处理。
                                WHEN c.channel_name GLOB '[0-9]*' THEN NULL
                                ELSE NULLIF(c.channel_name, '')
                            END,
                            ''
                        )
                    WHEN c.channel_type = 2 THEN COALESCE(
                        -- 群名以 group 实体为权威：优先它，避免历史上被写坏的
                        -- channel_name（如误写成裸 channel_id）永久盖住真正的群名。
                        (
                            SELECT NULLIF(g.name, '')
                            FROM \"group\" g
                            WHERE g.group_id = c.channel_id
                            LIMIT 1
                        ),
                        NULLIF(c.channel_name, ''),
                        (
                            SELECT NULLIF(group_concat(name_part, '、'), '')
                            FROM (
                                SELECT COALESCE(
                                    NULLIF(gm.alias, ''),
                                    NULLIF(u.alias, ''),
                                    NULLIF(u.nickname, ''),
                                    NULLIF(u.username, '')
                                    -- 这里曾经兜底 `CAST(gm.user_id AS TEXT)`：一个成员
                                    -- 资料没同步到，群名里就混进一串数字。缺资料的成员
                                    -- 直接**跳过**（下面 WHERE 过滤掉 NULL），用其他成员
                                    -- 的名字拼——一个陌生成员不该毁掉整个群的标题。
                                ) AS name_part
                                FROM group_member gm
                                LEFT JOIN \"user\" u ON u.user_id = gm.user_id
                                WHERE gm.group_id = c.channel_id
                                  AND gm.status = 0
                                ORDER BY gm.role ASC, gm.joined_at ASC, gm.user_id ASC
                                LIMIT 3
                            )
                        ),
                        -- 全都拿不到 → **空串**，由 UI 渲染本地化的「群聊」。
                        -- 曾经兜底 `CAST(c.channel_id AS TEXT)`，于是刚被拉进的群在
                        -- group 实体到达前显示成一串 channel_id。群不用发布屏障：
                        -- typed「群聊」是合理占位，藏掉整个群反而让用户没有入口。
                        ''
                    )
                    ELSE c.channel_name
                END AS resolved_channel_name,
                c.channel_remark,
                c.avatar,
                unread_count, top, mute,
                -- 与 list_channels 同一套语义：没有消息就没有时间（spec §16），
                -- 不拿 c.updated_at（行被写过的时间）冒充最后消息时间。
                COALESCE(lm.created_at, NULLIF(c.last_msg_timestamp, 0), 0)
                    AS resolved_last_msg_timestamp,
                COALESCE(lm.id, c.last_local_message_id) AS resolved_last_local_message_id,
                COALESCE(lm.content, c.last_msg_content, '') AS resolved_last_msg_content,
                c.version,
                c.updated_at,
                CASE WHEN c.channel_type = 1 THEN COALESCE(
                    c.peer_user_id,
                    CASE
                        WHEN c.channel_name GLOB '[0-9]*' AND c.channel_name <> ''
                        THEN CAST(c.channel_name AS INTEGER)
                        ELSE NULL
                    END
                ) ELSE NULL END AS peer_user_id,
                COALESCE(
                    (SELECT g.member_count FROM \"group\" g WHERE g.group_id = c.channel_id),
                    0
                ) AS resolved_member_count,
                -- DM 对端身份判定用(显示名单点:userType==系统 -> 语言包替换):
                -- 本地 user 实体在场时即刻可判,零网络零二次处理。
                (SELECT u2.user_type FROM \"user\" u2 WHERE u2.user_id = CASE WHEN c.channel_type = 1 THEN COALESCE(
                    c.peer_user_id,
                    CASE WHEN c.channel_name GLOB '[0-9]*' AND c.channel_name <> '' THEN CAST(c.channel_name AS INTEGER) ELSE NULL END
                ) ELSE NULL END LIMIT 1) AS peer_user_type,
                (SELECT NULLIF(u2.username, '') FROM \"user\" u2 WHERE u2.user_id = CASE WHEN c.channel_type = 1 THEN COALESCE(
                    c.peer_user_id,
                    CASE WHEN c.channel_name GLOB '[0-9]*' AND c.channel_name <> '' THEN CAST(c.channel_name AS INTEGER) ELSE NULL END
                ) ELSE NULL END LIMIT 1) AS peer_username,
                -- DM 对端头像:channel.avatar 常为空,真源在本地 user 实体——列表/会话页
                -- 零网络即可渲染真实头像(local-first 缓存文件按 uid 探测也依赖它非空)。
                (SELECT NULLIF(u2.avatar, '') FROM \"user\" u2 WHERE u2.user_id = CASE WHEN c.channel_type = 1 THEN COALESCE(
                    c.peer_user_id,
                    CASE WHEN c.channel_name GLOB '[0-9]*' AND c.channel_name <> '' THEN CAST(c.channel_name AS INTEGER) ELSE NULL END
                ) ELSE NULL END LIMIT 1) AS peer_avatar_url,
                    -- 最后一条消息是否已撤回。原来这两个字段在行映射里被写死成 false，
                    -- SQL 压根没查——于是撤回消息的会话在列表里没有任何预览：内容被
                    -- 服务端清空了（spec 的占位契约），而客户端又不知道该显示「已撤回」。
                    COALESCE((SELECT me.revoke FROM message_extra me WHERE me.message_id = lm.id), 0)
                        AS resolved_last_msg_revoked, lm.type AS resolved_last_msg_type
             FROM channel c
             -- P1-17：last message 三个字段一次取齐（原来 3 个独立相关子查询各扫
             -- 一遍索引，且并发写入下可能取到不同消息）。timeline 优先语义不变。
             LEFT JOIN message lm ON lm.id = (
                 SELECT m.id
                 FROM message m
                 WHERE m.channel_id = c.channel_id
                   AND m.channel_type = c.channel_type
                 -- 预览行选择必须与 list_messages 显示排序同构（spec §2.5）：
                 -- pending 最新端；已确认按 pts；到达序会在乱序补投时选中旧消息。
                 ORDER BY
                     COALESCE(m.pts, 0) DESC,
                     CASE WHEN COALESCE(m.server_message_id, 0) <= 0 THEN 1 ELSE 0 END DESC,
                     COALESCE(m.server_message_id, 0) DESC,
                     m.id DESC
                 LIMIT 1
             )
             WHERE c.channel_id = ?1
               AND COALESCE(c.is_deleted, 0) = 0
             LIMIT 1",
        ).map_err(|e| Error::Storage(format!("prepare channel by id: {e}")))?;
        let mut channel = query.query_row(
            params![channel_id as i64],
            |row| {
                Ok(StoredChannel {
                    channel_id: row.get::<_, i64>(0)? as u64,
                    channel_type: row.get::<_, i32>(1)?,
                    channel_name: row.get::<_, String>(2)?,
                    channel_remark: row.get::<_, String>(3)?,
                    avatar: row.get::<_, String>(4)?,
                    unread_count: row.get::<_, i32>(5)?,
                    top: row.get::<_, i32>(6)?,
                    mute: row.get::<_, i32>(7)?,
                    last_msg_timestamp: row.get::<_, Option<i64>>(8)?.unwrap_or_default(),
                    last_local_message_id: row.get::<_, Option<i64>>(9)?.unwrap_or_default() as u64,
                    last_msg_content: row.get::<_, String>(10)?,
                    version: row.get::<_, i64>(11)?,
                    updated_at: row.get::<_, i64>(12)?,
                    peer_user_id: row.get::<_, Option<i64>>(13)?.map(|v| v as u64),
                    member_count: row.get::<_, i64>(14)?,
                    peer_user_type: row.get::<_, Option<i32>>(15)?,
                    peer_username: row.get::<_, Option<String>>(16)?,
                    peer_avatar_url: row.get::<_, Option<String>>(17)?,
                last_message_type: row.get::<_, Option<i32>>(19)?,
                last_message_is_revoked: row.get::<_, i32>(18).unwrap_or(0) != 0,
                })
            },
        )
        .optional()
        .map_err(|e| Error::Storage(format!("get channel by id: {e}")))?;
        if let Some(existing) = channel.as_mut() {
            existing.unread_count =
                self.resolve_channel_unread_on_read(&conn, existing)?;
        }
        Ok(channel)
    }

    pub fn list_channels(
        &self,
        uid: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredChannel>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT
                    c.channel_id,
                    c.channel_type,
                    CASE
                        -- DM 标题：只用真实身份，**任何分支都不回退 uid**
                        -- （spec CLIENT_GLOBAL_STATE_AND_IDENTITY_STORE_SPEC §27.5）。
                        -- 名字拿不到就返回空串，由 UI 显示 typed loading 占位，等 user
                        -- 实体到达后自然刷新——宁可显示「加载中」，也不给用户看一串数字。
                        WHEN c.channel_type = 1 THEN COALESCE(
                            (
                                SELECT COALESCE(
                                    NULLIF(u.alias, ''),
                                    NULLIF(u.nickname, ''),
                                    NULLIF(u.username, '')
                                )
                                FROM (
                                    SELECT COALESCE(
                                        c.peer_user_id,
                                        -- 存量兼容：老版本把对端 uid 写进了 channel_name。
                                        -- 这里只拿它**反推对端身份**去 JOIN，绝不当名字显示。
                                        CASE
                                            WHEN c.channel_name GLOB '[0-9]*' AND c.channel_name <> ''
                                            THEN CAST(c.channel_name AS INTEGER)
                                            ELSE NULL
                                        END
                                    ) AS peer_user_id
                                ) peer
                                LEFT JOIN friend f ON f.user_id = peer.peer_user_id
                                LEFT JOIN \"user\" u ON u.user_id = COALESCE(f.user_id, peer.peer_user_id)
                                WHERE peer.peer_user_id IS NOT NULL
                                LIMIT 1
                            ),
                            CASE
                                WHEN NULLIF(c.channel_name, '') IN ('1', '__system_1__') THEN NULL
                                -- 纯数字的 channel_name 是存量脏数据（老版本写进去的 uid），
                                -- 不是名字。当成「没有名字」处理。
                                WHEN c.channel_name GLOB '[0-9]*' THEN NULL
                                ELSE NULLIF(c.channel_name, '')
                            END,
                            ''
                        )
                        WHEN c.channel_type = 2 THEN COALESCE(
                            -- 群名以 group 实体为权威（见上方单条查询同注释）。
                            (
                                SELECT NULLIF(g.name, '')
                                FROM \"group\" g
                                WHERE g.group_id = c.channel_id
                                LIMIT 1
                            ),
                            NULLIF(c.channel_name, ''),
                            (
                                SELECT NULLIF(group_concat(name_part, '、'), '')
                                FROM (
                                    SELECT COALESCE(
                                        NULLIF(gm.alias, ''),
                                        NULLIF(u.alias, ''),
                                        NULLIF(u.nickname, ''),
                                        NULLIF(u.username, '')
                                        -- 与 list_channels 同口径：缺资料的成员跳过，
                                        -- 不拿 uid 充数（见那边的注释）。
                                    ) AS name_part
                                    FROM group_member gm
                                    LEFT JOIN \"user\" u ON u.user_id = gm.user_id
                                    WHERE gm.group_id = c.channel_id
                                      AND gm.status = 0
                                    ORDER BY gm.role ASC, gm.joined_at ASC, gm.user_id ASC
                                    LIMIT 3
                                )
                            ),
                            -- 全都拿不到 → **空串**，由 UI 渲染本地化的「群聊」。
                            -- 这里曾经兜底 `CAST(c.channel_id AS TEXT)`，于是刚被拉进
                            -- 的群在 group 实体到达前显示成一串 channel_id。
                            -- 与 DM 不同，群不需要发布屏障：typed「群聊」是合理的占位，
                            -- 藏掉整个群反而让用户没有入口（也不能因为某个成员资料缺失
                            -- 就阻塞整个群）。
                            ''
                        )
                        ELSE c.channel_name
                    END AS resolved_channel_name,
                    c.channel_remark,
                    c.avatar,
                    unread_count, top, mute,
                    -- 排序键是**最后一条消息的时间**，没有消息就没有时间（spec §16）。
                    -- 原来兜底到 c.updated_at，而那是「这行本地被写过」的时间：新装或全量
                    -- 同步会把所有频道的 updated_at 刷成「现在」，于是一堆从来没说过话的
                    -- 会话集体排到列表最上面、且没有预览——看起来完全像「聊天记录没加载
                    -- 出来」。生产实测：11 个空 DM 的时间戳落在同一个 25ms 窗口里。
                    COALESCE(lm.created_at, NULLIF(c.last_msg_timestamp, 0), 0)
                        AS resolved_last_msg_timestamp,
                    COALESCE(lm.id, c.last_local_message_id) AS resolved_last_local_message_id,
                    COALESCE(lm.content, c.last_msg_content, '') AS resolved_last_msg_content,
                    c.version,
                    c.updated_at,
                    CASE WHEN c.channel_type = 1 THEN COALESCE(
                        c.peer_user_id,
                        CASE
                            WHEN c.channel_name GLOB '[0-9]*' AND c.channel_name <> ''
                            THEN CAST(c.channel_name AS INTEGER)
                            ELSE NULL
                        END
                    ) ELSE NULL END AS peer_user_id,
                    COALESCE(
                        (SELECT g.member_count FROM \"group\" g WHERE g.group_id = c.channel_id),
                        0
                    ) AS resolved_member_count,
                    (SELECT u2.user_type FROM \"user\" u2 WHERE u2.user_id = CASE WHEN c.channel_type = 1 THEN COALESCE(
                        c.peer_user_id,
                        CASE WHEN c.channel_name GLOB '[0-9]*' AND c.channel_name <> '' THEN CAST(c.channel_name AS INTEGER) ELSE NULL END
                    ) ELSE NULL END LIMIT 1) AS peer_user_type,
                    (SELECT NULLIF(u2.username, '') FROM \"user\" u2 WHERE u2.user_id = CASE WHEN c.channel_type = 1 THEN COALESCE(
                        c.peer_user_id,
                        CASE WHEN c.channel_name GLOB '[0-9]*' AND c.channel_name <> '' THEN CAST(c.channel_name AS INTEGER) ELSE NULL END
                    ) ELSE NULL END LIMIT 1) AS peer_username,
                    (SELECT NULLIF(u2.avatar, '') FROM \"user\" u2 WHERE u2.user_id = CASE WHEN c.channel_type = 1 THEN COALESCE(
                        c.peer_user_id,
                        CASE WHEN c.channel_name GLOB '[0-9]*' AND c.channel_name <> '' THEN CAST(c.channel_name AS INTEGER) ELSE NULL END
                    ) ELSE NULL END LIMIT 1) AS peer_avatar_url,
                    -- 最后一条消息是否已撤回。原来这两个字段在行映射里被写死成 false，
                    -- SQL 压根没查——于是撤回消息的会话在列表里没有任何预览：内容被
                    -- 服务端清空了（spec 的占位契约），而客户端又不知道该显示「已撤回」。
                    COALESCE((SELECT me.revoke FROM message_extra me WHERE me.message_id = lm.id), 0)
                        AS resolved_last_msg_revoked, lm.type AS resolved_last_msg_type
                 FROM channel c
                 -- P1-17：last message 三个字段一次取齐（原来每行 3 个相关子查询各扫
                 -- 一遍索引，低端机上列表刷新的主要成本；且并发写入下三个子查询可能
                 -- 取到不同消息）。timeline 优先语义不变。
                 LEFT JOIN message lm ON lm.id = (
                     SELECT m.id
                     FROM message m
                     WHERE m.channel_id = c.channel_id
                       AND m.channel_type = c.channel_type
                     -- 同 get_channel_by_id：预览行选择与显示排序同构（spec §2.5）
                     ORDER BY
                         COALESCE(m.pts, 0) DESC,
                         CASE WHEN COALESCE(m.server_message_id, 0) <= 0 THEN 1 ELSE 0 END DESC,
                         COALESCE(m.server_message_id, 0) DESC,
                         m.id DESC
                     LIMIT 1
                 )
                 -- 零消息 DM 不进会话列表（spec MESSAGE_HISTORY §16）。
                 --
                 -- 好友申请通过时 ensureDirectChannel 会建出 DM，它可能一条消息都没有。
                 -- 这种会话在服务端也是空的，请求多少次 history 都返回空——它不属于
                 -- 「历史没同步下来」，而是**根本没有历史**。好友关系体现在联系人列表，
                 -- 不该占会话列表的位置；用户从联系人点进去照样能打开空聊天页。
                 --
                 -- 判据用 resolved 时间戳而不是「本地有没有消息行」：新设备上消息还没补
                 -- 下来，但服务端投影给了 last_msg_timestamp，那种会话必须留在列表里。
                 --
                 -- 群不适用：刚被拉进的群还没人说话，从列表里藏掉就等于没有入口。
                 --
                 -- 发布屏障（CONVERSATION_DEPENDENCY_READINESS_SPEC §4）：
                 -- DM 的标题算不出来（本地还没有对端 user）时**不发布这一行**，
                 -- 而不是给 UI 一个空壳让它显示「加载中」。定向补齐到位后
                 -- 会话带着完整标题/头像/预览一次性出现。
                 --
                 -- 判据是「算出来的名字非空」而不是「user 行存在」，两个好处：
                 --   * 曾经就绪过的会话，即使这次刷新失败，旧快照仍在 user 表里，
                 --     名字照样算得出来 → **已展示的会话绝不会消失**；
                 --   * 系统会话、存量 channel_name 有真名的行，都不受影响。
                 -- 头像**不参与**判定：一张图片下载失败不该让整条会话不可见。
                 --
                 -- 过滤放在 WHERE（LIMIT 之前，§5.5）：请求 20 条就返回 20 条
                 -- 可展示的，不会出现「要 20 条、19 条未就绪、只拿到 1 条」。
                 WHERE COALESCE(c.is_deleted, 0) = 0
                   AND (c.channel_type <> 1 OR resolved_last_msg_timestamp > 0)
                   AND (c.channel_type <> 1 OR resolved_channel_name <> '')
                 ORDER BY c.top DESC, resolved_last_msg_timestamp DESC, c.channel_id DESC
                 LIMIT ?1 OFFSET ?2",
            )
            .map_err(|e| Error::Storage(format!("prepare list channels: {e}")))?;
        let rows = stmt
            .query_map(params![limit as i64, offset as i64], |row| {
                Ok(StoredChannel {
                    channel_id: row.get::<_, i64>(0)? as u64,
                    channel_type: row.get::<_, i32>(1)?,
                    channel_name: row.get::<_, String>(2)?,
                    channel_remark: row.get::<_, String>(3)?,
                    avatar: row.get::<_, String>(4)?,
                    unread_count: row.get::<_, i32>(5)?,
                    top: row.get::<_, i32>(6)?,
                    mute: row.get::<_, i32>(7)?,
                    last_msg_timestamp: row.get::<_, Option<i64>>(8)?.unwrap_or_default(),
                    last_local_message_id: row.get::<_, Option<i64>>(9)?.unwrap_or_default() as u64,
                    last_msg_content: row.get::<_, String>(10)?,
                    version: row.get::<_, i64>(11)?,
                    updated_at: row.get::<_, i64>(12)?,
                    peer_user_id: row.get::<_, Option<i64>>(13)?.map(|v| v as u64),
                    member_count: row.get::<_, i64>(14)?,
                    peer_user_type: row.get::<_, Option<i32>>(15)?,
                    peer_username: row.get::<_, Option<String>>(16)?,
                    peer_avatar_url: row.get::<_, Option<String>>(17)?,
                    last_message_type: row.get::<_, Option<i32>>(19)?,
                    last_message_is_revoked: row.get::<_, i32>(18).unwrap_or(0) != 0,
                })
            })
            .map_err(|e| Error::Storage(format!("query list channels: {e}")))?;

        let mut out = Vec::new();
        for row in rows {
            let mut channel =
                row.map_err(|e| Error::Storage(format!("decode list channels row: {e}")))?;
            channel.unread_count = self.resolve_channel_unread_on_read(&conn, &channel)?;
            out.push(channel);
        }
        Ok(out)
    }

    /// Stable, lightweight pagination for anti-entropy. Unlike the UI channel
    /// list this ordering does not change when new messages update previews.
    pub fn list_channel_identifiers_after(
        &self,
        uid: &str,
        after_channel_id: u64,
        after_channel_type: i32,
        limit: usize,
    ) -> Result<Vec<(u64, i32)>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT channel_id, channel_type
                 FROM channel
                 WHERE COALESCE(is_deleted, 0) = 0
                   AND (channel_id, channel_type) > (?1, ?2)
                 ORDER BY channel_id ASC, channel_type ASC
                 LIMIT ?3",
            )
            .map_err(|e| Error::Storage(format!("prepare channel identifiers: {e}")))?;
        let rows = stmt
            .query_map(
                params![
                    after_channel_id as i64,
                    after_channel_type,
                    limit.clamp(1, CHANNEL_SCAN_LIMIT) as i64
                ],
                |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i32>(1)?)),
            )
            .map_err(|e| Error::Storage(format!("query channel identifiers: {e}")))?;
        rows.map(|row| row.map_err(|e| Error::Storage(format!("decode channel identifier: {e}"))))
            .collect()
    }

    /// 设置本地 channel 隐藏标记。纯本地操作，不触达服务端。
    /// hidden=true 对应 is_deleted=1（主页列表不再显示）；hidden=false 取消隐藏。
    /// 返回值：true 表示命中行被更新，false 表示 channel 不存在。
    /// 因依赖未就绪而**暂未发布**的会话数量。
    ///
    /// spec §6：这些行不渲染成占位会话，但用户要能知道「还在同步」——
    /// 数字为 0 时 UI 不显示任何提示，非 0 且持续一段时间才提示，
    /// 避免正常情况下也闪一下横幅。
    pub fn unresolved_conversation_count(&self, uid: &str) -> Result<u32> {
        let peers = self.unresolved_dm_peers(uid, 1000)?;
        Ok(peers.len() as u32)
    }

    /// 这个 user 在本地**是否已经能算出显示名**。
    ///
    /// 定向补齐的完成判据必须是「目标实体到了」，不是「RPC 没报错」：服务端可能
    /// 因为可见性遮蔽、实体尚未生成或分页边界返回空页，那时请求是成功的、
    /// 依赖却仍然缺着。用返回码当完成信号，缺失的对端就再也不会被重试。
    ///
    /// 判据与 `list_channels` 解析 DM 标题的口径一致（alias / nickname / username
    /// 三者取其一非空），否则会出现「查询说就绪、标题仍是空」。
    pub fn has_displayable_user(&self, uid: &str, user_id: u64) -> Result<bool> {
        let conn = self.conn_for_user(uid)?;
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM \"user\"
                 WHERE user_id = ?1
                   AND COALESCE(
                         NULLIF(alias, ''),
                         NULLIF(nickname, ''),
                         NULLIF(username, '')
                       ) IS NOT NULL
                 LIMIT 1",
                params![user_id as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("has_displayable_user: {e}")))?;
        Ok(found.is_some())
    }

    /// 会话行的投影依赖哪个 user —— 反查：这个 user 的实体一旦落库/更新，
    /// 哪些会话的标题、头像需要重算。
    ///
    /// 目前只覆盖 DM：`list_channels` 里 DM 的标题是 JOIN `user` 表算出来的，
    /// user 不在本地时那一列是空串（**刻意不回退 uid**），UI 显示 typed loading。
    /// 群名以 `group` 实体为权威，成员变化不影响标题，故不在此列。
    ///
    /// 存量兼容：老版本把对端 uid 写进了 `channel_name`，与 `list_channels`
    /// 的解析口径保持一致，否则老会话补齐后依然刷不出名字。
    pub fn dm_channels_for_peer(&self, uid: &str, peer_user_id: u64) -> Result<Vec<u64>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT channel_id FROM channel
                 WHERE channel_type = 1
                   AND COALESCE(
                         peer_user_id,
                         CASE
                             WHEN channel_name GLOB '[0-9]*' AND channel_name <> ''
                             THEN CAST(channel_name AS INTEGER)
                             ELSE NULL
                         END
                       ) = ?1",
            )
            .map_err(|e| Error::Storage(format!("dm_channels_for_peer prepare: {e}")))?;
        let rows = stmt
            .query_map(params![peer_user_id as i64], |row| row.get::<_, i64>(0))
            .map_err(|e| Error::Storage(format!("dm_channels_for_peer query: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(
                row.map_err(|e| Error::Storage(format!("dm_channels_for_peer row: {e}")))? as u64,
            );
        }
        Ok(out)
    }

    /// 会话列表里**标题尚未就绪**的 DM 对端 uid（本地没有 user 实体）。
    ///
    /// 用于定向补齐：缺哪个补哪个，绝不因为一行缺名字就触发全量 user sync
    /// （CONVERSATION_DEPENDENCY_READINESS_SPEC §5.2）。
    pub fn unresolved_dm_peers(&self, uid: &str, limit: usize) -> Result<Vec<u64>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT peer FROM (
                     SELECT COALESCE(
                         c.peer_user_id,
                         CASE
                             WHEN c.channel_name GLOB '[0-9]*' AND c.channel_name <> ''
                             THEN CAST(c.channel_name AS INTEGER)
                             ELSE NULL
                         END
                     ) AS peer
                     FROM channel c
                     WHERE c.channel_type = 1 AND c.is_deleted = 0
                 )
                 WHERE peer IS NOT NULL
                   AND NOT EXISTS (
                       SELECT 1 FROM \"user\" u
                       WHERE u.user_id = peer
                         AND COALESCE(
                               NULLIF(u.alias, ''),
                               NULLIF(u.nickname, ''),
                               NULLIF(u.username, '')
                             ) IS NOT NULL
                   )
                 LIMIT ?1",
            )
            .map_err(|e| Error::Storage(format!("unresolved_dm_peers prepare: {e}")))?;
        let rows = stmt
            .query_map(params![limit as i64], |row| row.get::<_, i64>(0))
            .map_err(|e| Error::Storage(format!("unresolved_dm_peers query: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(
                row.map_err(|e| Error::Storage(format!("unresolved_dm_peers row: {e}")))? as u64,
            );
        }
        Ok(out)
    }

    pub fn set_channel_hidden(&self, uid: &str, channel_id: u64, hidden: bool) -> Result<bool> {
        let conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let affected = conn
            .execute(
                "UPDATE channel SET is_deleted = ?1, updated_at = ?2 WHERE channel_id = ?3",
                params![if hidden { 1 } else { 0 }, now_ms, channel_id as i64],
            )
            .map_err(|e| Error::Storage(format!("set_channel_hidden: {e}")))?;
        Ok(affected > 0)
    }

    /// 本地删除 channel：标记隐藏 + 清除所有相关消息及其附属表。
    /// 不触达服务端；附件文件清理由调用方（FFI 层）负责。
    /// 返回被删除的消息列表（包含 created_at / message_id，用于定位 canonical 附件目录）。
    pub fn delete_channel_local(&self, uid: &str, channel_id: u64) -> Result<Vec<StoredMessage>> {
        let messages = {
            let conn = self.conn_for_user(uid)?;
            let mut stmt = conn
                .prepare("SELECT id, created_at FROM message WHERE channel_id = ?1")
                .map_err(|e| Error::Storage(format!("prepare list channel messages: {e}")))?;
            let rows = stmt
                .query_map(params![channel_id as i64], |row| {
                    Ok(StoredMessage {
                        message_id: row.get::<_, i64>(0)? as u64,
                        server_message_id: None,
                        local_message_id: None,
                        channel_id,
                        channel_type: 0,
                        from_uid: 0,
                        message_type: 0,
                        content: String::new(),
                        status: 0,
                        created_at: row.get::<_, i64>(1)?,
                        updated_at: 0,
                        extra: String::new(),
                        revoked: false,
                        revoked_by: None,
                        mime_type: None,
                        media_downloaded: false,
                        thumb_status: 0,
                        delivered: false,
                        pts: None,
                    })
                })
                .map_err(|e| Error::Storage(format!("query channel messages: {e}")))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| Error::Storage(format!("decode channel message: {e}")))?);
            }
            out
        };

        let mut conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("delete_channel_local begin tx: {e}")))?;
        tx.execute(
            "UPDATE channel SET is_deleted = 1, updated_at = ?1 WHERE channel_id = ?2",
            params![now_ms, channel_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete_channel_local mark: {e}")))?;
        tx.execute(
            "DELETE FROM message_extra WHERE channel_id = ?1",
            params![channel_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete_channel_local message_extra: {e}")))?;
        tx.execute(
            "DELETE FROM message_reaction WHERE channel_id = ?1",
            params![channel_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete_channel_local message_reaction: {e}")))?;
        tx.execute(
            "DELETE FROM mention WHERE channel_id = ?1",
            params![channel_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete_channel_local mention: {e}")))?;
        tx.execute(
            "DELETE FROM reminder WHERE channel_id = ?1",
            params![channel_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete_channel_local reminder: {e}")))?;
        tx.execute(
            "DELETE FROM message WHERE channel_id = ?1",
            params![channel_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete_channel_local message: {e}")))?;
        tx.commit()
            .map_err(|e| Error::Storage(format!("delete_channel_local commit: {e}")))?;
        Ok(messages)
    }

    fn resolve_channel_unread_on_read(
        &self,
        conn: &Connection,
        channel: &StoredChannel,
    ) -> Result<i32> {
        // A covered head can only reduce the badge to zero. Avoid the
        // cursor and timeline queries entirely for already-clear rows.
        if channel.unread_count <= 0 {
            return Ok(0);
        }
        let covered = conn.prepare_cached(
            "SELECT EXISTS (
                SELECT 1 FROM channel_extra e
                 WHERE e.channel_id=?1 AND e.channel_type=?2 AND e.keep_pts >= (
                     SELECT NULLIF(MAX(pts),0) FROM message
                      WHERE channel_id=?1 AND channel_type=?2
                 )
            )"
        ).map_err(|e| Error::Storage(format!("prepare cursor coverage: {e}")))?
            .query_row(params![channel.channel_id as i64, channel.channel_type], |r| r.get::<_, bool>(0))
            .map_err(|e| Error::Storage(format!("read cursor coverage: {e}")))?;
        if !covered {
            return Ok(channel.unread_count);
        }
        conn.execute(
            "UPDATE channel SET unread_count=0, updated_at=?3
             WHERE channel_id=?1 AND channel_type=?2",
            params![channel.channel_id as i64, channel.channel_type, chrono::Utc::now().timestamp_millis()],
        ).map_err(|e| Error::Storage(format!("persist covered unread: {e}")))?;
        Ok(0)
    }

    /// 一条消息被撤回后，把它从该会话的未读角标里扣掉。
    ///
    /// 撤回的消息不该继续占着角标：用户点进去只会看到「消息已撤回」，没有任何东西可读，
    /// 而角标还在催他。
    ///
    /// **精确扣减，不是整体重算。** 重算（按本地 message 表数一遍未读）看着更"自愈"，
    /// 实际会把角标错误清零：本地 message 表未必含有构成未读的那些消息——新设备冷同步
    /// 时 channel 实体带着 unread=4 先到，消息还没拉下来，这时重算得 0，角标就没了。
    /// 扣减只依赖"这一条该不该减"，不依赖本地历史是否完整。
    ///
    /// 判定口径与入站时 `should_bump_unread` 严格对齐：别人发的、非系统消息、在读水位
    /// 之后的，才曾经被计入过。`channel_extra` 没有行时读水位视为 0——**没有读水位行就是
    /// 一次都没读过**，那这条必然是未读，正好也是角标亮着的那种情况。
    ///
    /// ⚠️ 调用方必须保证幂等：只在"这条消息此前未被标记撤回"时调用。
    /// [`Self::set_message_revoke`] 那条 UPDATE 没有"已撤回就跳过"的守卫，重放同一条
    /// 撤回事件照样报告更新成功，无脑扣减会把本该保留的未读一路啃到 0。
    fn discount_unread_for_revoked_message(
        conn: &Connection,
        uid_i64: i64,
        facts: &RevokedMessageFacts,
    ) -> Result<()> {
        let RevokedMessageFacts {
            channel_id,
            channel_type,
            from_uid,
            pts,
            message_type,
        } = *facts;

        // 自己发的从来没进过角标；系统消息同理（SYSTEM_MESSAGE_SPEC §6）。
        let system_type = privchat_protocol::message::ContentMessageType::System as i32;
        if from_uid == uid_i64 || message_type == system_type {
            return Ok(());
        }

        let keep_pts: i64 = conn
            .query_row(
                "SELECT keep_pts
                 FROM channel_extra
                 WHERE channel_id = ?1 AND channel_type = ?2
                 LIMIT 1",
                params![channel_id, channel_type],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("discount unread query keep_pts: {e}")))?
            .unwrap_or(0);
        // 已经读过它了，它不在角标里，减了就会误伤别的未读消息。
        if pts <= keep_pts {
            return Ok(());
        }

        conn.execute(
            "UPDATE channel
                SET unread_count = MAX(0, unread_count - 1), updated_at = ?2
              WHERE channel_id = ?1 AND unread_count > 0",
            params![channel_id, chrono::Utc::now().timestamp_millis()],
        )
        .map_err(|e| Error::Storage(format!("discount unread update channel: {e}")))?;
        Ok(())
    }

    /// 在把消息改写成「消息已撤回」**之前**，把扣角标要用到的事实抓下来。
    ///
    /// 必须提前抓：撤回那条 UPDATE 会把 `type` 置 0，事后再读就分不出这条原本是不是
    /// 系统消息了。
    fn load_revoked_message_facts(
        conn: &Connection,
        message_id: i64,
    ) -> Result<Option<RevokedMessageFacts>> {
        conn.query_row(
            "SELECT channel_id, channel_type, from_uid, COALESCE(pts, 0), type
             FROM message
             WHERE id = ?1
             LIMIT 1",
            params![message_id],
            |r| {
                Ok(RevokedMessageFacts {
                    channel_id: r.get(0)?,
                    channel_type: r.get(1)?,
                    from_uid: r.get(2)?,
                    pts: r.get(3)?,
                    message_type: r.get(4)?,
                })
            },
        )
        .optional()
        .map_err(|e| Error::Storage(format!("load revoked message facts: {e}")))
    }

    /// 这条消息此前是否已被标记撤回。用于让撤回的副作用（扣角标）只发生一次。
    fn is_message_already_revoked(conn: &Connection, message_id: i64) -> Result<bool> {
        let revoked: Option<i64> = conn
            .query_row(
                "SELECT revoke FROM message_extra WHERE message_id = ?1 LIMIT 1",
                params![message_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("query message revoked flag: {e}")))?;
        Ok(revoked.unwrap_or(0) != 0)
    }

    pub fn upsert_channel_extra(&self, uid: &str, input: &UpsertChannelExtraInput) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO channel_extra (
                channel_id, channel_type, browse_to, keep_pts, keep_offset_y,
                draft, version, draft_updated_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8
             )
             ON CONFLICT(channel_id, channel_type) DO UPDATE SET
                browse_to=excluded.browse_to,
                keep_pts=excluded.keep_pts,
                keep_offset_y=excluded.keep_offset_y,
                draft=excluded.draft,
                version=excluded.version,
                draft_updated_at=excluded.draft_updated_at",
            params![
                input.channel_id as i64,
                input.channel_type,
                input.browse_to as i64,
                input.keep_pts as i64,
                input.keep_offset_y,
                input.draft,
                now_ms,
                input.draft_updated_at as i64
            ],
        )
        .map_err(|e| Error::Storage(format!("upsert channel_extra: {e}")))?;
        Ok(())
    }

    pub fn get_channel_extra(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
    ) -> Result<Option<StoredChannelExtra>> {
        let conn = self.conn_for_user(uid)?;
        conn.query_row(
            "SELECT
                channel_id, channel_type, browse_to, keep_pts, keep_offset_y,
                draft, draft_updated_at, version, peer_read_pts
             FROM channel_extra
             WHERE channel_id = ?1 AND channel_type = ?2
             LIMIT 1",
            params![channel_id as i64, channel_type],
            |row| {
                Ok(StoredChannelExtra {
                    channel_id: row.get::<_, i64>(0)? as u64,
                    channel_type: row.get::<_, i32>(1)?,
                    browse_to: row.get::<_, i64>(2)? as u64,
                    keep_pts: row.get::<_, i64>(3)? as u64,
                    keep_offset_y: row.get::<_, i32>(4)?,
                    draft: row.get::<_, String>(5)?,
                    draft_updated_at: row.get::<_, i64>(6)? as u64,
                    version: row.get::<_, i64>(7)?,
                    peer_read_pts: row.get::<_, i64>(8)? as u64,
                })
            },
        )
        .optional()
        .map_err(|e| Error::Storage(format!("get channel_extra: {e}")))
    }

    /// Persist peer read pts (monotonic max) into channel_extra.
    pub fn save_peer_read_pts(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
        peer_read_pts: u64,
    ) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "INSERT INTO channel_extra (channel_id, channel_type, peer_read_pts)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(channel_id, channel_type) DO UPDATE SET
                peer_read_pts = MAX(channel_extra.peer_read_pts, excluded.peer_read_pts)",
            params![channel_id as i64, channel_type, peer_read_pts as i64],
        )
        .map_err(|e| Error::Storage(format!("save_peer_read_pts: {e}")))?;
        Ok(())
    }

    /// Get peer read pts for a channel (cold start query).
    pub fn get_peer_read_pts(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
    ) -> Result<Option<u64>> {
        let conn = self.conn_for_user(uid)?;
        let pts: Option<i64> = conn
            .query_row(
                "SELECT peer_read_pts FROM channel_extra
                 WHERE channel_id = ?1 AND channel_type = ?2
                 LIMIT 1",
                params![channel_id as i64, channel_type],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("get_peer_read_pts: {e}")))?;
        Ok(pts.filter(|&v| v > 0).map(|v| v as u64))
    }

    pub fn upsert_user(&self, uid: &str, input: &UpsertUserInput) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        Self::execute_upsert_user(&conn, input)?;
        Ok(())
    }

    /// Apply one authoritative user-sync page in one SQLite transaction.
    ///
    /// A fresh large account can contain thousands of related users. Committing
    /// every row separately monopolizes the DB actor for minutes and prevents
    /// channels/messages from being read after `CriticalReady`.
    pub fn batch_upsert_users(&self, uid: &str, inputs: &[UpsertUserInput]) -> Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn_for_user(uid)?;
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("batch upsert users begin tx: {e}")))?;
        for input in inputs {
            Self::execute_upsert_user(&tx, input)?;
        }
        tx.commit()
            .map_err(|e| Error::Storage(format!("batch upsert users commit: {e}")))
    }

    fn execute_upsert_user(conn: &Connection, input: &UpsertUserInput) -> Result<()> {
        conn.execute(
            UPSERT_USER_SQL,
            params![
                input.user_id as i64,
                input.username,
                input.nickname,
                input.alias,
                input.avatar.clone().unwrap_or_default(),
                input.user_type,
                if input.is_deleted { 1 } else { 0 },
                input.channel_id,
                input.version,
                input.updated_at,
                if input.avatar.is_some() { 1 } else { 0 }
            ],
        )
        .map_err(|e| Error::Storage(format!("upsert user: {e}")))?;
        Ok(())
    }

    /// AVATAR_CACHE_SPEC P1: 读 user 行的头像缓存状态（cached_url + local_path）。
    pub fn get_user_avatar_cache(
        &self,
        uid: &str,
        user_id: u64,
    ) -> Result<Option<UserAvatarCacheRow>> {
        let conn = self.conn_for_user(uid)?;
        conn.query_row(
            "SELECT avatar_cached_url, avatar_local_path FROM user WHERE user_id = ?1 LIMIT 1",
            params![user_id as i64],
            |row| {
                Ok(UserAvatarCacheRow {
                    avatar_cached_url: row.get::<_, String>(0)?,
                    avatar_local_path: row.get::<_, String>(1)?,
                })
            },
        )
        .optional()
        .map_err(|e| Error::Storage(format!("get user avatar cache: {e}")))
    }

    /// AVATAR_CACHE_SPEC P1: 下载成功后落库缓存状态。
    ///
    /// `AND avatar = ?2` 守卫：下载期间用户又换了头像（avatar 列已是新 URL）
    /// 则本次不写，返回 false——新 URL 会触发下一轮下载。
    pub fn set_user_avatar_cache(
        &self,
        uid: &str,
        user_id: u64,
        url: &str,
        local_path: &str,
    ) -> Result<bool> {
        let conn = self.conn_for_user(uid)?;
        let changed = conn
            .execute(
                "UPDATE user SET avatar_local_path = ?3, avatar_cached_url = ?2
                 WHERE user_id = ?1 AND avatar = ?2",
                params![user_id as i64, url, local_path],
            )
            .map_err(|e| Error::Storage(format!("set user avatar cache: {e}")))?;
        Ok(changed > 0)
    }

    /// 显式 re-cache（CLIENT_GLOBAL_STATE §4.3 / AVATAR_CACHE_SPEC P2）：调用方**已明确**知道
    /// `url` 是该用户当前新头像（如自己上传后）。与 [`Self::set_user_avatar_cache`] 不同——
    /// **不走** `AND avatar = ?2` 门控（自己上传时 SDK user 行 avatar 列可能还没同步到新 url），
    /// 而是把 avatar / avatar_local_path / avatar_cached_url 三者一起对齐到 (url, path)。
    /// 仅应在**下载成功后**调用；下载失败绝不调用 ⇒ 旧本地缓存不被污染。
    pub fn force_set_user_avatar_cache(
        &self,
        uid: &str,
        user_id: u64,
        url: &str,
        local_path: &str,
    ) -> Result<bool> {
        let conn = self.conn_for_user(uid)?;
        let changed = conn
            .execute(
                "UPDATE user SET avatar = ?2, avatar_local_path = ?3, avatar_cached_url = ?2
                 WHERE user_id = ?1",
                params![user_id as i64, url, local_path],
            )
            .map_err(|e| Error::Storage(format!("force set user avatar cache: {e}")))?;
        Ok(changed > 0)
    }

    pub fn update_user_alias(&self, uid: &str, user_id: u64, alias: Option<String>) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "UPDATE user SET alias = ?2, updated_at = ?3 WHERE user_id = ?1",
            params![user_id as i64, alias, chrono::Utc::now().timestamp_millis()],
        )
        .map_err(|e| Error::Storage(format!("update_user_alias: {e}")))?;
        Ok(())
    }

    pub fn get_user_by_id(&self, uid: &str, user_id: u64) -> Result<Option<StoredUser>> {
        let conn = self.conn_for_user(uid)?;
        conn.query_row(
            "SELECT
                user_id, username, nickname, alias, avatar, user_type, is_deleted, channel_id, version, updated_at, avatar_local_path
             FROM user
             WHERE user_id = ?1
             LIMIT 1",
            params![user_id as i64],
            |row| {
                Ok(StoredUser {
                    user_id: row.get::<_, i64>(0)? as u64,
                    username: row.get::<_, Option<String>>(1)?,
                    nickname: row.get::<_, Option<String>>(2)?,
                    alias: row.get::<_, Option<String>>(3)?,
                    avatar: row.get::<_, String>(4)?,
                    user_type: row.get::<_, i32>(5)?,
                    is_deleted: row.get::<_, i32>(6)? != 0,
                    channel_id: row.get::<_, String>(7)?,
                    version: row.get::<_, i64>(8)?,
                    updated_at: row.get::<_, i64>(9)?,
                    avatar_local_path: row.get::<_, String>(10)?,
                })
            },
        )
        .optional()
        .map_err(|e| Error::Storage(format!("get user by id: {e}")))
    }

    pub fn list_users_by_ids(&self, uid: &str, user_ids: &[u64]) -> Result<Vec<StoredUser>> {
        if user_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn_for_user(uid)?;
        let placeholders = std::iter::repeat("?")
            .take(user_ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT user_id, username, nickname, alias, avatar, user_type, is_deleted, channel_id, version, updated_at, avatar_local_path
             FROM user
             WHERE user_id IN ({})
             ORDER BY version DESC, user_id DESC",
            placeholders
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| Error::Storage(format!("prepare list users by ids: {e}")))?;
        let params_dyn = rusqlite::params_from_iter(user_ids.iter().map(|v| *v as i64));
        let rows = stmt
            .query_map(params_dyn, |row| {
                Ok(StoredUser {
                    user_id: row.get::<_, i64>(0)? as u64,
                    username: row.get::<_, Option<String>>(1)?,
                    nickname: row.get::<_, Option<String>>(2)?,
                    alias: row.get::<_, Option<String>>(3)?,
                    avatar: row.get::<_, String>(4)?,
                    user_type: row.get::<_, i32>(5)?,
                    is_deleted: row.get::<_, i32>(6)? != 0,
                    channel_id: row.get::<_, String>(7)?,
                    version: row.get::<_, i64>(8)?,
                    updated_at: row.get::<_, i64>(9)?,
                    avatar_local_path: row.get::<_, String>(10)?,
                })
            })
            .map_err(|e| Error::Storage(format!("query list users by ids: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| Error::Storage(format!("decode list users by ids: {e}")))?);
        }
        Ok(out)
    }

    pub fn upsert_friend(&self, uid: &str, input: &UpsertFriendInput) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "INSERT INTO friend (
                user_id, tags, is_pinned, created_at, version, updated_at,
                status, is_outgoing, request_message, request_source, request_source_id
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(user_id) DO UPDATE SET
                tags=excluded.tags,
                is_pinned=excluded.is_pinned,
                created_at=excluded.created_at,
                version=excluded.version,
                updated_at=excluded.updated_at,
                status=excluded.status,
                is_outgoing=excluded.is_outgoing,
                request_message=excluded.request_message,
                request_source=excluded.request_source,
                request_source_id=excluded.request_source_id
             WHERE excluded.version >= friend.version",
            params![
                input.user_id as i64,
                input.tags,
                if input.is_pinned { 1 } else { 0 },
                input.created_at,
                input.version,
                input.updated_at,
                input.status as i64,
                input.is_outgoing.map(|v| if v { 1i64 } else { 0i64 }),
                input.request_message,
                input.request_source,
                input.request_source_id,
            ],
        )
        .map_err(|e| Error::Storage(format!("upsert friend: {e}")))?;
        Ok(())
    }

    pub fn delete_friend(&self, uid: &str, user_id: u64) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "DELETE FROM friend WHERE user_id = ?1",
            params![user_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete friend: {e}")))?;
        // PROFILE_VISIBILITY P1: username 是好友级字段(friend 实体携带);
        // 解除好友后清掉本地残留,公开投影不含它。
        conn.execute(
            "UPDATE user SET username = '' WHERE user_id = ?1",
            params![user_id as i64],
        )
        .map_err(|e| Error::Storage(format!("clear unfriended username: {e}")))?;
        Ok(())
    }

    pub fn list_friends(
        &self,
        uid: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredFriend>> {
        let conn = self.conn_for_user(uid)?;
        // F-sync.2: friend 表现在同时承载 accepted 好友和各种 request 态行；
        // 公开 list_friends 只返 status=1（accepted）—— request 态走
        // list_friend_requests 单独查。
        let mut stmt = conn
            .prepare(
                "SELECT
                    f.user_id,
                    u.username,
                    u.nickname,
                    u.alias,
                    COALESCE(u.avatar, ''),
                    f.tags,
                    f.is_pinned,
                    f.created_at,
                    f.version,
                    f.updated_at,
                    f.status,
                    f.is_outgoing,
                    f.request_message,
                    f.request_source,
                    f.request_source_id,
                    COALESCE(u.avatar_local_path, '')
                 FROM friend f
                 LEFT JOIN \"user\" u ON u.user_id = f.user_id
                 WHERE f.status = 1
                 ORDER BY f.is_pinned DESC, f.version DESC, f.user_id DESC
                 LIMIT ?1 OFFSET ?2",
            )
            .map_err(|e| Error::Storage(format!("prepare list friends: {e}")))?;
        let rows = stmt
            .query_map(params![limit as i64, offset as i64], |row| {
                Ok(StoredFriend {
                    user_id: row.get::<_, i64>(0)? as u64,
                    username: row.get::<_, Option<String>>(1)?,
                    nickname: row.get::<_, Option<String>>(2)?,
                    alias: row.get::<_, Option<String>>(3)?,
                    avatar: row.get::<_, String>(4)?,
                    tags: row.get::<_, Option<String>>(5)?,
                    is_pinned: row.get::<_, i32>(6)? != 0,
                    created_at: row.get::<_, i64>(7)?,
                    version: row.get::<_, i64>(8)?,
                    updated_at: row.get::<_, i64>(9)?,
                    status: row.get::<_, i64>(10)? as i16,
                    is_outgoing: row.get::<_, Option<i64>>(11)?.map(|v| v != 0),
                    request_message: row.get::<_, Option<String>>(12)?,
                    request_source: row.get::<_, Option<String>>(13)?,
                    request_source_id: row.get::<_, Option<String>>(14)?,
                    avatar_local_path: row.get::<_, String>(15)?,
                })
            })
            .map_err(|e| Error::Storage(format!("query list friends: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| Error::Storage(format!("decode list friends: {e}")))?);
        }
        Ok(out)
    }

    /// F-sync.2: 列出好友申请（非 accepted/non-blocked 行）。
    ///
    /// 调用方按 [`crate::FriendRequestDirection`] 指定 sent / received；
    /// `statuses` 是 i16 数组（status 取值集合，留空 = 0/3/4/5 全要）。
    pub fn list_friend_requests(
        &self,
        uid: &str,
        outgoing: bool,
        statuses: &[i16],
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredFriend>> {
        let conn = self.conn_for_user(uid)?;
        // SQLite 不便走 bind 数组，把 status 集合 inline 进 SQL（来自代码不来自
        // 用户输入，无注入风险）；空集合时退化为所有非-accepted-非-blocked 行。
        let status_filter = if statuses.is_empty() {
            "f.status IN (0,3,4,5)".to_string()
        } else {
            let in_list = statuses
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(",");
            format!("f.status IN ({})", in_list)
        };
        let outgoing_filter = if outgoing {
            "f.is_outgoing = 1"
        } else {
            "f.is_outgoing = 0"
        };
        let sql = format!(
            "SELECT
                f.user_id,
                u.username,
                u.nickname,
                u.alias,
                COALESCE(u.avatar, ''),
                f.tags,
                f.is_pinned,
                f.created_at,
                f.version,
                f.updated_at,
                f.status,
                f.is_outgoing,
                f.request_message,
                f.request_source,
                f.request_source_id,
                COALESCE(u.avatar_local_path, '')
             FROM friend f
             LEFT JOIN \"user\" u ON u.user_id = f.user_id
             WHERE {status_filter} AND {outgoing_filter}
             ORDER BY f.updated_at DESC, f.user_id DESC
             LIMIT ?1 OFFSET ?2"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| Error::Storage(format!("prepare list friend_requests: {e}")))?;
        let rows = stmt
            .query_map(params![limit as i64, offset as i64], |row| {
                Ok(StoredFriend {
                    user_id: row.get::<_, i64>(0)? as u64,
                    username: row.get::<_, Option<String>>(1)?,
                    nickname: row.get::<_, Option<String>>(2)?,
                    alias: row.get::<_, Option<String>>(3)?,
                    avatar: row.get::<_, String>(4)?,
                    tags: row.get::<_, Option<String>>(5)?,
                    is_pinned: row.get::<_, i32>(6)? != 0,
                    created_at: row.get::<_, i64>(7)?,
                    version: row.get::<_, i64>(8)?,
                    updated_at: row.get::<_, i64>(9)?,
                    status: row.get::<_, i64>(10)? as i16,
                    is_outgoing: row.get::<_, Option<i64>>(11)?.map(|v| v != 0),
                    request_message: row.get::<_, Option<String>>(12)?,
                    request_source: row.get::<_, Option<String>>(13)?,
                    request_source_id: row.get::<_, Option<String>>(14)?,
                    avatar_local_path: row.get::<_, String>(15)?,
                })
            })
            .map_err(|e| Error::Storage(format!("query list friend_requests: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| Error::Storage(format!("decode list friend_requests: {e}")))?);
        }
        Ok(out)
    }

    pub fn upsert_blacklist_entry(&self, uid: &str, input: &UpsertBlacklistInput) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "INSERT INTO blacklist (blocked_user_id, created_at, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(blocked_user_id) DO UPDATE SET
                created_at=excluded.created_at,
                updated_at=excluded.updated_at",
            params![
                input.blocked_user_id as i64,
                input.created_at,
                input.updated_at
            ],
        )
        .map_err(|e| Error::Storage(format!("upsert blacklist entry: {e}")))?;
        Ok(())
    }

    pub fn delete_blacklist_entry(&self, uid: &str, blocked_user_id: u64) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "DELETE FROM blacklist WHERE blocked_user_id = ?1",
            params![blocked_user_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete blacklist entry: {e}")))?;
        Ok(())
    }

    pub fn list_blacklist_entries(
        &self,
        uid: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredBlacklistEntry>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT blocked_user_id, created_at, updated_at
                 FROM blacklist
                 ORDER BY updated_at DESC, blocked_user_id DESC
                 LIMIT ?1 OFFSET ?2",
            )
            .map_err(|e| Error::Storage(format!("prepare list blacklist entries: {e}")))?;
        let rows = stmt
            .query_map(params![limit as i64, offset as i64], |row| {
                Ok(StoredBlacklistEntry {
                    blocked_user_id: row.get::<_, i64>(0)? as u64,
                    created_at: row.get::<_, i64>(1)?,
                    updated_at: row.get::<_, i64>(2)?,
                })
            })
            .map_err(|e| Error::Storage(format!("query list blacklist entries: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(
                row.map_err(|e| Error::Storage(format!("decode list blacklist entries: {e}")))?,
            );
        }
        Ok(out)
    }

    pub fn upsert_group(&self, uid: &str, input: &UpsertGroupInput) -> Result<()> {
        self.upsert_group_batch(uid, std::slice::from_ref(input))
    }

    pub fn upsert_group_batch(&self, uid: &str, rows: &[UpsertGroupInput]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn_for_user(uid)?;
        let tx = conn.transaction()
            .map_err(|e| Error::Storage(format!("begin group batch: {e}")))?;
        Self::write_group_rows(&tx, rows)?;
        tx.commit().map_err(|e| Error::Storage(format!("commit group batch: {e}")))
    }

    fn write_group_rows(conn: &Connection, rows: &[UpsertGroupInput]) -> Result<()> {
        let mut statement = conn.prepare_cached(
            "INSERT INTO \"group\" (group_id, name, avatar, owner_id, is_dismissed, created_at, version, updated_at, member_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, COALESCE(?9, 0))
             ON CONFLICT(group_id) DO UPDATE SET
                name=excluded.name,
                avatar=excluded.avatar,
                owner_id=excluded.owner_id,
                is_dismissed=excluded.is_dismissed,
                created_at=excluded.created_at,
                version=excluded.version,
                updated_at=excluded.updated_at,
                -- member_count 为 None（?9 = NULL）时保留旧值，不被 0 冲掉
                member_count=COALESCE(?9, \"group\".member_count)
             WHERE excluded.version >= \"group\".version"
        ).map_err(|e| Error::Storage(format!("prepare group upsert: {e}")))?;
        for input in rows {
            statement.execute(params![
                    input.group_id as i64,
                    input.name,
                    input.avatar,
                    input.owner_id.map(|v| v as i64),
                    if input.is_dismissed { 1 } else { 0 },
                    input.created_at,
                    input.version,
                    input.updated_at,
                    input.member_count
            ]).map_err(|e| Error::Storage(format!("upsert group: {e}")))?;
        }
        Ok(())
    }

    pub fn get_group_by_id(&self, uid: &str, group_id: u64) -> Result<Option<StoredGroup>> {
        let conn = self.conn_for_user(uid)?;
        conn.query_row(
            "SELECT group_id, name, avatar, owner_id, is_dismissed, created_at, version, updated_at
             FROM \"group\"
             WHERE group_id = ?1
             LIMIT 1",
            params![group_id as i64],
            |row| {
                Ok(StoredGroup {
                    group_id: row.get::<_, i64>(0)? as u64,
                    name: row.get::<_, Option<String>>(1)?,
                    avatar: row.get::<_, String>(2)?,
                    owner_id: row.get::<_, Option<i64>>(3)?.map(|v| v as u64),
                    is_dismissed: row.get::<_, i32>(4)? != 0,
                    created_at: row.get::<_, i64>(5)?,
                    version: row.get::<_, i64>(6)?,
                    updated_at: row.get::<_, i64>(7)?,
                })
            },
        )
        .optional()
        .map_err(|e| Error::Storage(format!("get group by id: {e}")))
    }

    pub fn list_groups(&self, uid: &str, limit: usize, offset: usize) -> Result<Vec<StoredGroup>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT group_id, name, avatar, owner_id, is_dismissed, created_at, version, updated_at
                 FROM \"group\"
                 ORDER BY version DESC, group_id DESC
                 LIMIT ?1 OFFSET ?2",
            )
            .map_err(|e| Error::Storage(format!("prepare list groups: {e}")))?;
        let rows = stmt
            .query_map(params![limit as i64, offset as i64], |row| {
                Ok(StoredGroup {
                    group_id: row.get::<_, i64>(0)? as u64,
                    name: row.get::<_, Option<String>>(1)?,
                    avatar: row.get::<_, String>(2)?,
                    owner_id: row.get::<_, Option<i64>>(3)?.map(|v| v as u64),
                    is_dismissed: row.get::<_, i32>(4)? != 0,
                    created_at: row.get::<_, i64>(5)?,
                    version: row.get::<_, i64>(6)?,
                    updated_at: row.get::<_, i64>(7)?,
                })
            })
            .map_err(|e| Error::Storage(format!("query list groups: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| Error::Storage(format!("decode list groups: {e}")))?);
        }
        Ok(out)
    }

    pub fn upsert_group_member(&self, uid: &str, input: &UpsertGroupMemberInput) -> Result<()> {
        Self::write_group_member(&*self.conn_for_user(uid)?, input)
    }

    fn write_group_member(conn: &Connection, input: &UpsertGroupMemberInput) -> Result<()> {
        conn.execute(
            "INSERT INTO group_member (
                group_id, user_id, role, status, alias, is_muted, joined_at, version, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(group_id, user_id) DO UPDATE SET
                role=excluded.role,
                status=excluded.status,
                alias=excluded.alias,
                is_muted=excluded.is_muted,
                joined_at=excluded.joined_at,
                version=excluded.version,
                updated_at=excluded.updated_at
             WHERE excluded.version >= group_member.version",
            params![
                input.group_id as i64,
                input.user_id as i64,
                input.role,
                input.status,
                input.alias,
                if input.is_muted { 1 } else { 0 },
                input.joined_at,
                input.version,
                input.updated_at
            ],
        )
        .map_err(|e| Error::Storage(format!("upsert group member: {e}")))?;
        Ok(())
    }

    pub fn delete_group_member(&self, uid: &str, group_id: u64, user_id: u64) -> Result<()> {
        Self::remove_group_member(&*self.conn_for_user(uid)?, group_id, user_id)
    }

    fn remove_group_member(conn: &Connection, group_id: u64, user_id: u64) -> Result<()> {
        conn.execute(
            "DELETE FROM group_member WHERE group_id = ?1 AND user_id = ?2",
            params![group_id as i64, user_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete group member: {e}")))?;
        Ok(())
    }

    pub(crate) fn apply_member_batch(&self, uid: &str, changes: &[MemberChange]) -> Result<()> {
        if changes.is_empty() || changes.len() > MEMBER_BATCH_LIMIT {
            return Err(Error::InvalidState("invalid group member batch size".into()));
        }
        let mut conn = self.conn_for_user(uid)?;
        let tx = conn.transaction()
            .map_err(|e| Error::Storage(format!("begin group member sync: {e}")))?;
        for change in changes {
            match change {
                MemberChange::Upsert(input) => Self::write_group_member(&tx, input)?,
                MemberChange::Delete(group, user) => Self::remove_group_member(&tx, *group, *user)?,
            }
        }
        tx.commit().map_err(|e| Error::Storage(format!("commit group member sync: {e}")))
    }

    pub fn list_group_members(
        &self,
        uid: &str,
        group_id: u64,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredGroupMember>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT
                    gm.group_id, gm.user_id, gm.role, gm.status, NULLIF(TRIM(gm.alias), ''),
                    NULLIF(TRIM(u.username), ''), NULLIF(TRIM(u.nickname), ''),
                    NULLIF(TRIM(u.alias), ''), COALESCE(u.avatar, ''),
                    COALESCE(u.user_type, 0),
                    gm.is_muted, gm.joined_at, gm.version, gm.updated_at
                 FROM group_member AS gm
                 LEFT JOIN user AS u ON u.user_id = gm.user_id AND u.is_deleted = 0
                 WHERE gm.group_id = ?1 AND gm.status = 0
                 ORDER BY gm.version DESC, gm.user_id DESC
                 LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| Error::Storage(format!("prepare list group members: {e}")))?;
        let rows = stmt
            .query_map(
                params![group_id as i64, limit as i64, offset as i64],
                |row| {
                    let user_id = row.get::<_, i64>(1)? as u64;
                    let group_alias = row.get::<_, Option<String>>(4)?;
                    let username = row.get::<_, Option<String>>(5)?;
                    let nickname = row.get::<_, Option<String>>(6)?;
                    let user_alias = row.get::<_, Option<String>>(7)?;
                    let display_name = resolve_group_member_display_name(
                        group_alias.as_deref(),
                        user_alias.as_deref(),
                        nickname.as_deref(),
                        username.as_deref(),
                        user_id,
                    );
                    Ok(StoredGroupMember {
                        group_id: row.get::<_, i64>(0)? as u64,
                        user_id,
                        role: row.get::<_, i32>(2)?,
                        status: row.get::<_, i32>(3)?,
                        alias: group_alias,
                        username,
                        nickname,
                        user_alias,
                        display_name,
                        avatar: row.get::<_, String>(8)?,
                        user_type: row.get::<_, i32>(9)?,
                        is_muted: row.get::<_, i32>(10)? != 0,
                        joined_at: row.get::<_, i64>(11)?,
                        version: row.get::<_, i64>(12)?,
                        updated_at: row.get::<_, i64>(13)?,
                    })
                },
            )
            .map_err(|e| Error::Storage(format!("query list group members: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| Error::Storage(format!("decode list group members: {e}")))?);
        }
        Ok(out)
    }

    pub fn upsert_channel_member(&self, uid: &str, input: &UpsertChannelMemberInput) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "INSERT INTO channel_member (
                channel_id, channel_type, member_uid, member_name, member_remark, member_avatar,
                member_invite_uid, role, status, is_deleted, robot, version, created_at, updated_at,
                extra, forbidden_expiration_time, member_avatar_cache_key
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
             ON CONFLICT(channel_id, channel_type, member_uid) DO UPDATE SET
                member_name=excluded.member_name,
                member_remark=excluded.member_remark,
                member_avatar=excluded.member_avatar,
                member_invite_uid=excluded.member_invite_uid,
                role=excluded.role,
                status=excluded.status,
                is_deleted=excluded.is_deleted,
                robot=excluded.robot,
                version=excluded.version,
                created_at=excluded.created_at,
                updated_at=excluded.updated_at,
                extra=excluded.extra,
                forbidden_expiration_time=excluded.forbidden_expiration_time,
                member_avatar_cache_key=excluded.member_avatar_cache_key",
            params![
                input.channel_id as i64,
                input.channel_type,
                input.member_uid as i64,
                input.member_name,
                input.member_remark,
                input.member_avatar,
                input.member_invite_uid as i64,
                input.role,
                input.status,
                if input.is_deleted { 1 } else { 0 },
                input.robot,
                input.version,
                input.created_at,
                input.updated_at,
                input.extra,
                input.forbidden_expiration_time,
                input.member_avatar_cache_key
            ],
        )
        .map_err(|e| Error::Storage(format!("upsert channel_member: {e}")))?;
        Ok(())
    }

    pub fn list_channel_members(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredChannelMember>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT channel_id, channel_type, member_uid, member_name, member_remark, member_avatar,
                        member_invite_uid, role, status, is_deleted, robot, version, created_at, updated_at,
                        extra, forbidden_expiration_time, member_avatar_cache_key
                 FROM channel_member
                 WHERE channel_id = ?1 AND channel_type = ?2
                 ORDER BY updated_at DESC, member_uid DESC
                 LIMIT ?3 OFFSET ?4",
            )
            .map_err(|e| Error::Storage(format!("prepare list channel members: {e}")))?;
        let rows = stmt
            .query_map(
                params![channel_id as i64, channel_type, limit as i64, offset as i64],
                |row| {
                    Ok(StoredChannelMember {
                        channel_id: row.get::<_, i64>(0)? as u64,
                        channel_type: row.get::<_, i32>(1)?,
                        member_uid: row.get::<_, i64>(2)? as u64,
                        member_name: row.get::<_, String>(3)?,
                        member_remark: row.get::<_, String>(4)?,
                        member_avatar: row.get::<_, String>(5)?,
                        member_invite_uid: row.get::<_, i64>(6)? as u64,
                        role: row.get::<_, i32>(7)?,
                        status: row.get::<_, i32>(8)?,
                        is_deleted: row.get::<_, i32>(9)? != 0,
                        robot: row.get::<_, i32>(10)?,
                        version: row.get::<_, i64>(11)?,
                        created_at: row.get::<_, i64>(12)?,
                        updated_at: row.get::<_, i64>(13)?,
                        extra: row.get::<_, String>(14)?,
                        forbidden_expiration_time: row.get::<_, i64>(15)?,
                        member_avatar_cache_key: row.get::<_, String>(16)?,
                    })
                },
            )
            .map_err(|e| Error::Storage(format!("query list channel members: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| Error::Storage(format!("decode channel member row: {e}")))?);
        }
        Ok(out)
    }

    pub fn delete_channel_member(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
        member_uid: u64,
    ) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "DELETE FROM channel_member
             WHERE channel_id = ?1 AND channel_type = ?2 AND member_uid = ?3",
            params![channel_id as i64, channel_type, member_uid as i64],
        )
        .map_err(|e| Error::Storage(format!("delete channel member: {e}")))?;
        Ok(())
    }

    pub fn upsert_message_reaction(
        &self,
        uid: &str,
        input: &UpsertMessageReactionInput,
    ) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "INSERT INTO message_reaction (
                channel_id, channel_type, uid, name, emoji, message_id, seq, is_deleted, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(message_id, uid, emoji) DO UPDATE SET
                channel_id=excluded.channel_id,
                channel_type=excluded.channel_type,
                name=excluded.name,
                seq=excluded.seq,
                is_deleted=excluded.is_deleted,
                created_at=excluded.created_at",
            params![
                input.channel_id as i64,
                input.channel_type,
                input.uid as i64,
                input.name,
                input.emoji,
                input.message_id as i64,
                input.seq,
                if input.is_deleted { 1 } else { 0 },
                input.created_at
            ],
        )
        .map_err(|e| Error::Storage(format!("upsert message_reaction: {e}")))?;
        Ok(())
    }

    pub fn list_message_reactions(
        &self,
        uid: &str,
        message_id: u64,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredMessageReaction>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT id, channel_id, channel_type, uid, name, emoji, message_id, seq, is_deleted, created_at
                 FROM message_reaction
                 WHERE message_id = ?1
                 ORDER BY seq DESC, id DESC
                 LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| Error::Storage(format!("prepare list message_reactions: {e}")))?;
        let rows = stmt
            .query_map(
                params![message_id as i64, limit as i64, offset as i64],
                |row| {
                    Ok(StoredMessageReaction {
                        id: row.get::<_, i64>(0)? as u64,
                        channel_id: row.get::<_, i64>(1)? as u64,
                        channel_type: row.get::<_, i32>(2)?,
                        uid: row.get::<_, i64>(3)? as u64,
                        name: row.get::<_, String>(4)?,
                        emoji: row.get::<_, String>(5)?,
                        message_id: row.get::<_, i64>(6)? as u64,
                        seq: row.get::<_, i64>(7)?,
                        is_deleted: row.get::<_, i32>(8)? != 0,
                        created_at: row.get::<_, i64>(9)?,
                    })
                },
            )
            .map_err(|e| Error::Storage(format!("query list message_reactions: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| Error::Storage(format!("decode message_reaction row: {e}")))?);
        }
        Ok(out)
    }

    pub fn record_mention(&self, uid: &str, input: &MentionInput) -> Result<u64> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "INSERT OR IGNORE INTO mention (
                message_id, channel_id, channel_type, mentioned_user_id, sender_id, is_mention_all, created_at, is_read
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
            params![
                input.message_id as i64,
                input.channel_id as i64,
                input.channel_type,
                input.mentioned_user_id as i64,
                input.sender_id as i64,
                if input.is_mention_all { 1 } else { 0 },
                input.created_at
            ],
        )
        .map_err(|e| Error::Storage(format!("record mention: {e}")))?;
        Ok(conn.last_insert_rowid() as u64)
    }

    pub fn get_unread_mention_count(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
        user_id: u64,
    ) -> Result<i32> {
        let conn = self.conn_for_user(uid)?;
        conn.query_row(
            "SELECT COUNT(*) FROM mention
             WHERE channel_id = ?1 AND channel_type = ?2
               AND mentioned_user_id = ?3 AND is_read = 0",
            params![channel_id as i64, channel_type, user_id as i64],
            |row| row.get::<_, i32>(0),
        )
        .map_err(|e| Error::Storage(format!("get unread mention count: {e}")))
    }

    pub fn list_unread_mention_message_ids(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
        user_id: u64,
        limit: usize,
    ) -> Result<Vec<u64>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT message_id FROM mention
                 WHERE channel_id = ?1 AND channel_type = ?2
                   AND mentioned_user_id = ?3 AND is_read = 0
                 ORDER BY created_at DESC
                 LIMIT ?4",
            )
            .map_err(|e| Error::Storage(format!("prepare unread mention message ids: {e}")))?;
        let rows = stmt
            .query_map(
                params![
                    channel_id as i64,
                    channel_type,
                    user_id as i64,
                    limit as i64
                ],
                |row| Ok(row.get::<_, i64>(0)? as u64),
            )
            .map_err(|e| Error::Storage(format!("query unread mention message ids: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| Error::Storage(format!("decode unread mention id: {e}")))?);
        }
        Ok(out)
    }

    pub fn mark_mention_read(&self, uid: &str, message_id: u64, user_id: u64) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "UPDATE mention SET is_read = 1
             WHERE message_id = ?1 AND mentioned_user_id = ?2",
            params![message_id as i64, user_id as i64],
        )
        .map_err(|e| Error::Storage(format!("mark mention read: {e}")))?;
        Ok(())
    }

    pub fn mark_all_mentions_read(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
        user_id: u64,
    ) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "UPDATE mention SET is_read = 1
             WHERE channel_id = ?1 AND channel_type = ?2
               AND mentioned_user_id = ?3 AND is_read = 0",
            params![channel_id as i64, channel_type, user_id as i64],
        )
        .map_err(|e| Error::Storage(format!("mark all mentions read: {e}")))?;
        Ok(())
    }

    pub fn get_all_unread_mention_counts(
        &self,
        uid: &str,
        user_id: u64,
    ) -> Result<Vec<UnreadMentionCount>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT channel_id, channel_type, COUNT(*) as unread_count
                 FROM mention
                 WHERE mentioned_user_id = ?1 AND is_read = 0
                 GROUP BY channel_id, channel_type",
            )
            .map_err(|e| Error::Storage(format!("prepare unread mention counts: {e}")))?;
        let rows = stmt
            .query_map(params![user_id as i64], |row| {
                Ok(UnreadMentionCount {
                    channel_id: row.get::<_, i64>(0)? as u64,
                    channel_type: row.get::<_, i32>(1)?,
                    unread_count: row.get::<_, i32>(2)?,
                })
            })
            .map_err(|e| Error::Storage(format!("query unread mention counts: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(
                row.map_err(|e| Error::Storage(format!("decode unread mention counts row: {e}")))?,
            );
        }
        Ok(out)
    }

    pub fn upsert_reminder(&self, uid: &str, input: &UpsertReminderInput) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "INSERT INTO reminder (
                reminder_id, message_id, pts, channel_id, channel_type, uid, type, text, data,
                is_locate, version, done, need_upload, publisher
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(reminder_id) DO UPDATE SET
                message_id=excluded.message_id,
                pts=excluded.pts,
                channel_id=excluded.channel_id,
                channel_type=excluded.channel_type,
                uid=excluded.uid,
                type=excluded.type,
                text=excluded.text,
                data=excluded.data,
                is_locate=excluded.is_locate,
                version=excluded.version,
                done=excluded.done,
                need_upload=excluded.need_upload,
                publisher=excluded.publisher",
            params![
                input.reminder_id as i64,
                input.message_id as i64,
                input.pts,
                input.channel_id as i64,
                input.channel_type,
                input.uid as i64,
                input.reminder_type,
                input.text,
                input.data,
                if input.is_locate { 1 } else { 0 },
                input.version,
                if input.done { 1 } else { 0 },
                if input.need_upload { 1 } else { 0 },
                input.publisher.map(|v| v as i64)
            ],
        )
        .map_err(|e| Error::Storage(format!("upsert reminder: {e}")))?;
        Ok(())
    }

    pub fn list_pending_reminders(
        &self,
        uid: &str,
        reminder_uid: u64,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<StoredReminder>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT id, reminder_id, message_id, pts, channel_id, channel_type, uid, type, text, data,
                        is_locate, version, done, need_upload, publisher
                 FROM reminder
                 WHERE uid = ?1 AND done = 0
                 ORDER BY version DESC, id DESC
                 LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| Error::Storage(format!("prepare list pending reminders: {e}")))?;
        let rows = stmt
            .query_map(
                params![reminder_uid as i64, limit as i64, offset as i64],
                |row| {
                    Ok(StoredReminder {
                        id: row.get::<_, i64>(0)? as u64,
                        reminder_id: row.get::<_, i64>(1)? as u64,
                        message_id: row.get::<_, i64>(2)? as u64,
                        pts: row.get::<_, i64>(3)?,
                        channel_id: row.get::<_, i64>(4)? as u64,
                        channel_type: row.get::<_, i32>(5)?,
                        uid: row.get::<_, i64>(6)? as u64,
                        reminder_type: row.get::<_, i32>(7)?,
                        text: row.get::<_, String>(8)?,
                        data: row.get::<_, String>(9)?,
                        is_locate: row.get::<_, i32>(10)? != 0,
                        version: row.get::<_, i64>(11)?,
                        done: row.get::<_, i32>(12)? != 0,
                        need_upload: row.get::<_, i32>(13)? != 0,
                        publisher: row.get::<_, Option<i64>>(14)?.map(|v| v as u64),
                    })
                },
            )
            .map_err(|e| Error::Storage(format!("query list pending reminders: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| Error::Storage(format!("decode pending reminder row: {e}")))?);
        }
        Ok(out)
    }

    pub fn mark_reminder_done(&self, uid: &str, reminder_id: u64, done: bool) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "UPDATE reminder SET done = ?1 WHERE reminder_id = ?2",
            params![if done { 1 } else { 0 }, reminder_id as i64],
        )
        .map_err(|e| Error::Storage(format!("mark reminder done: {e}")))?;
        Ok(())
    }

    pub fn mark_message_sent(
        &self,
        uid: &str,
        message_id: u64,
        server_message_id: u64,
        message_seq: u32,
    ) -> Result<()> {
        let mut conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("mark message sent begin tx: {e}")))?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM message WHERE id = ?1 LIMIT 1",
                params![message_id as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("mark message sent find message: {e}")))?;
        let Some(_) = exists else {
            return Err(Error::Storage(format!(
                "mark message sent failed: message.id={} not found",
                message_id
            )));
        };
        tx.execute(
            "DELETE FROM message
             WHERE server_message_id = ?1 AND id != ?2",
            params![server_message_id as i64, message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("mark message sent dedupe: {e}")))?;
        // SDK-HISTORY-1（MESSAGE_HISTORY spec §2.5）：ack 里的 message_seq 就是该消息的
        // per-channel pts。此前被丢弃导致自发消息本地 pts 恒 0，显示排序无法以
        // (pts, server_message_id) 为权威。order_seq 一并写入（upsert 乱序回退 guard 用它）。
        let updated = tx
            .execute(
                "UPDATE message
                 SET server_message_id = ?1, status = 2, updated_at = ?2,
                     pts = ?4, order_seq = ?4
                 WHERE id = ?3",
                params![
                    server_message_id as i64,
                    now_ms,
                    message_id as i64,
                    message_seq as i64
                ],
            )
            .map_err(|e| Error::Storage(format!("mark message sent: {e}")))?;
        if updated == 0 {
            return Err(Error::Storage(format!(
                "mark message sent failed: message.id={} not found",
                message_id
            )));
        }
        tx.commit()
            .map_err(|e| Error::Storage(format!("mark message sent commit: {e}")))?;
        Ok(())
    }

    /// 入队一条出站命令：**置为发送中与写入 outbox 在同一事务**。
    ///
    /// MESSAGE_SPEC §8.3。`message` 与 outbox 同库，所以「本地已记录要发这条」
    /// 是一个原子事实；事务失败就两者都没有，调用方收到错误即可，不存在
    /// 「消息说在发、队列里却没有」这种中间态。
    pub fn outbox_enqueue(
        &self,
        uid: &str,
        local_message_id: u64,
        command_type: &str,
        channel_id: u64,
        payload: &[u8],
        route_key: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.conn_for_user(uid)?;
        Self::enqueue_on(
            &mut conn,
            local_message_id,
            command_type,
            channel_id,
            payload,
            route_key,
        )
    }

    fn enqueue_on(
        conn: &mut Connection,
        local_message_id: u64,
        command_type: &str,
        channel_id: u64,
        payload: &[u8],
        route_key: Option<&str>,
    ) -> Result<()> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("outbox enqueue begin tx: {e}")))?;
        // command_id 必须由**服务端可见的**幂等身份派生，也就是 Snowflake
        // `message.local_message_id`——不是 SQLite 的 `message.id`（那只在本机
        // 这个库里稳定，换设备/重装就没了意义）。CODEX-2 把三个 ID 分权正是
        // 为了不再混用：id=本地行身份，local_message_id=幂等，
        // server_message_id=网络身份。
        let snowflake: i64 = tx
            .query_row(
                "SELECT local_message_id FROM message WHERE id = ?1",
                params![local_message_id as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("outbox enqueue read identity: {e}")))?
            .unwrap_or(0);
        if snowflake <= 0 {
            return Err(Error::MissingLocalMessageId {
                message_id: local_message_id,
            });
        }
        let command_id = format!("msg:{snowflake}");

        tx.execute(
            "UPDATE message SET status = 1, updated_at = ?2 WHERE id = ?1",
            params![local_message_id as i64, now_ms],
        )
        .map_err(|e| Error::Storage(format!("outbox enqueue mark sending: {e}")))?;
        tx.execute(
            "INSERT INTO outbox
                 (command_id, command_type, message_id, channel_id, payload, route_key,
                  status, retry_count, next_attempt_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', 0, 0, ?7, ?7)
             ON CONFLICT(command_id) DO UPDATE SET
                 payload = excluded.payload,
                 route_key = excluded.route_key,
                 status = 'pending',
                 next_attempt_at = 0,
                 updated_at = excluded.updated_at",
            params![
                command_id,
                command_type,
                local_message_id as i64,
                channel_id as i64,
                payload,
                route_key,
                now_ms
            ],
        )
        .map_err(|e| Error::Storage(format!("outbox enqueue insert: {e}")))?;
        tx.commit()
            .map_err(|e| Error::Storage(format!("outbox enqueue commit: {e}")))?;
        Ok(())
    }

    /// 把旧 sled 队列里**尚未发出**的命令搬进 SQLite outbox，一次性。
    ///
    /// 不做这一步，从旧版本升上来的用户，队列里那些还没发出去的消息会永远留在
    /// sled 里没人消费——用户看到的就是几条永远「发送中」。
    ///
    /// 幂等：靠 `command_id` 唯一约束；重复运行不会重复入队。搬完把 sled 里的
    /// 项删掉，避免下次启动再扫一遍。
    ///
    /// 显式迁移已有用户库。冷启动走下方已准备好的连接，防止再次初始化。
    pub fn migrate_sled_queues_into_outbox(
        &self,
        uid: &str,
        paths: &StoragePaths,
    ) -> Result<SledQueueMigration> {
        let mut conn = self.conn_for_user(uid)?;
        Self::migrate_prepared_queues(&mut conn, paths)
    }

    fn migrate_prepared_queues(
        conn: &mut Connection,
        paths: &StoragePaths,
    ) -> Result<SledQueueMigration> {
        let mut moved = 0usize;
        let mut remaining = 0usize;
        let mut quarantined = 0usize;

        let mut drain = |db_path: &Path, command_type: &str| -> Result<()> {
            // ensure_user_storage creates these directories even on new accounts.
            // Opening an empty one would create a legacy database on every shard.
            match std::fs::read_dir(db_path) {
                Ok(mut entries) => match entries.next() {
                    None => return Ok(()),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(Error::Storage(format!("inspect queue: {e}"))),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(Error::Storage(format!("inspect queue: {e}"))),
            }
            let db = Self::open_db(db_path)?;
            let mut done: Vec<Vec<u8>> = Vec::new();
            for row in db.iter() {
                let (k, v) = row.map_err(|e| Error::Storage(format!("legacy queue iter: {e}")))?;
                let Ok(key) = <[u8; 8]>::try_from(k.as_ref()) else {
                    // 不是 8 字节的键说明这条记录本身就坏了，重试一万次也还是
                    // 坏的。丢掉并计数，不能既不搬走也不删除——那会被当成
                    // 「搬完了」，或者每次启动都重新扫一遍。
                    quarantined += 1;
                    tracing::warn!(
                        key_len = k.len(),
                        "legacy queue key is not a message id; discarding"
                    );
                    done.push(k.to_vec());
                    continue;
                };
                let message_id = u64::from_be_bytes(key);
                // 本地行没了就没什么可发的了。
                let exists: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM message WHERE id = ?1)",
                        params![message_id as i64],
                        |row| row.get(0),
                    )
                    .map_err(|e| Error::Storage(format!("check legacy message: {e}")))?;
                if !exists {
                    done.push(k.to_vec());
                    continue;
                }
                match Self::enqueue_on(conn, message_id, command_type, 0, &v, None) {
                    Ok(()) => {
                        moved += 1;
                        done.push(k.to_vec());
                    }
                    Err(e) => {
                        // 区分两类失败：
                        //   永久（缺 local_message_id、消息行本身不可用）——重试
                        //     多少次都一样。隔离它：把消息标成本地失败，丢掉命令，
                        //     否则每次 ensure_user_storage 都要重扫一遍、重打一次
                        //     日志，形成 I/O 与日志风暴。
                        //   瞬时（磁盘忙等）——留在原地，本进程后续继续搬。
                        if matches!(e, Error::MissingLocalMessageId { .. }) {
                            // 永久错误。隔离它——但**只有把消息标成失败真的落库了
                            // 才能删命令**：状态写失败还删命令的话，唯一的发送依据
                            // 没了，消息却还显示发送中，这是不可恢复的丢失。
                            match Self::update_status_on(conn, message_id, 3) {
                                Ok(()) => {
                                    quarantined += 1;
                                    tracing::warn!(
                                        message_id,
                                        error = %e,
                                        "legacy queue item cannot be migrated; message marked failed"
                                    );
                                    done.push(k.to_vec());
                                }
                                Err(status_err) => {
                                    remaining += 1;
                                    tracing::warn!(
                                        message_id,
                                        error = %status_err,
                                        "could not mark the message failed; keeping the legacy command"
                                    );
                                }
                            }
                        } else {
                            remaining += 1;
                            tracing::warn!(
                                message_id,
                                error = %e,
                                "legacy queue item not migrated; will retry"
                            );
                        }
                    }
                }
            }
            for key in done {
                if let Err(e) = db.remove(&key) {
                    // 删不掉就还在，下轮会重扫；计入 remaining 而不是假装搬完。
                    remaining += 1;
                    tracing::warn!(error = %e, "legacy queue remove failed");
                }
            }
            db.flush()
                .map_err(|e| Error::Storage(format!("legacy queue flush: {e}")))?;
            Ok(())
        };

        drain(&paths.normal_queue_path, "message")?;
        for file_path in &paths.file_queue_paths {
            drain(file_path, "attachment")?;
        }
        Ok(SledQueueMigration {
            moved,
            remaining,
            quarantined,
        })
    }

    pub(crate) fn message_pending(&self, uid: &str, id: u64) -> Result<bool> {
        self.conn_for_user(uid)?
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM outbox
                 WHERE command_type = 'message' AND status = 'pending' AND message_id = ?1)",
                params![id as i64],
                |row| row.get(0),
            )
            .map_err(|e| Error::Storage(format!("pending message lookup: {e}")))
    }

    /// 到期的出站命令，最老的先来。
    /// `(local_message_id, command_type, channel_id, payload, route_key, retry_count)`
    pub fn outbox_peek(
        &self,
        uid: &str,
        command_type: &str,
        limit: usize,
        now_ms: i64,
    ) -> Result<Vec<(u64, String, u64, Vec<u8>, Option<String>, i64)>> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn
            .prepare(
                "SELECT message_id, command_type, channel_id, payload, route_key, retry_count
                 FROM outbox
                 WHERE command_type = ?1 AND status = 'pending' AND next_attempt_at <= ?2
                   AND message_id IS NOT NULL
                 ORDER BY created_at ASC, id ASC
                 LIMIT ?3",
            )
            .map_err(|e| Error::Storage(format!("outbox peek prepare: {e}")))?;
        let rows = stmt
            .query_map(params![command_type, now_ms, limit as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)? as u64,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? as u64,
                    row.get::<_, Vec<u8>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .map_err(|e| Error::Storage(format!("outbox peek query: {e}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| Error::Storage(format!("outbox peek collect: {e}")))?;
        Ok(rows)
    }

    /// 确认送达：**更新消息与删除 outbox 行在同一事务**。
    ///
    /// 这是整个设计的要点。两件事一起提交，所以不存在「服务端有、本地没有」
    /// 或「本地已发、队列还在」的窗口：事务失败就整体回滚，outbox 行原样还在，
    /// 重试沿用同一个 `local_message_id`，服务端按幂等返回同样的结果。
    pub fn outbox_ack_sent(
        &self,
        uid: &str,
        local_message_id: u64,
        server_message_id: u64,
        message_seq: u32,
    ) -> Result<()> {
        let mut conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("outbox ack begin tx: {e}")))?;
        tx.execute(
            "DELETE FROM message WHERE server_message_id = ?1 AND id != ?2",
            params![server_message_id as i64, local_message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("outbox ack dedupe: {e}")))?;
        let updated = tx
            .execute(
                "UPDATE message
                 SET server_message_id = ?1, status = 2, updated_at = ?2,
                     pts = ?4, order_seq = ?4
                 WHERE id = ?3",
                params![
                    server_message_id as i64,
                    now_ms,
                    local_message_id as i64,
                    message_seq as i64
                ],
            )
            .map_err(|e| Error::Storage(format!("outbox ack update message: {e}")))?;
        if updated == 0 {
            return Err(Error::Storage(format!(
                "outbox ack failed: message.id={local_message_id} not found"
            )));
        }
        tx.execute(
            "DELETE FROM outbox WHERE message_id = ?1",
            params![local_message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("outbox ack delete row: {e}")))?;
        tx.commit()
            .map_err(|e| Error::Storage(format!("outbox ack commit: {e}")))?;
        Ok(())
    }

    /// 发送失败：记一次重试与下次时间。行保留。
    pub fn outbox_bump_retry(
        &self,
        uid: &str,
        local_message_id: u64,
        next_attempt_at: i64,
        last_error: &str,
    ) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE outbox
             SET retry_count = retry_count + 1, next_attempt_at = ?2,
                 last_error = ?3, updated_at = ?4
             WHERE message_id = ?1",
            params![local_message_id as i64, next_attempt_at, last_error, now_ms],
        )
        .map_err(|e| Error::Storage(format!("outbox bump retry: {e}")))?;
        Ok(())
    }

    /// 服务端拒绝：**标记消息失败与删除命令在同一事务**。
    ///
    /// 分两步写的话，崩在中间要么消息显示失败但命令还在队列（下轮再发一次被拒
    /// 的消息），要么命令没了而消息永远停在发送中。
    pub fn outbox_reject(&self, uid: &str, local_message_id: u64, status: i64) -> Result<()> {
        let mut conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("outbox reject begin tx: {e}")))?;
        tx.execute(
            "UPDATE message SET status = ?2, updated_at = ?3 WHERE id = ?1",
            params![local_message_id as i64, status, now_ms],
        )
        .map_err(|e| Error::Storage(format!("outbox reject mark message: {e}")))?;
        tx.execute(
            "DELETE FROM outbox WHERE message_id = ?1",
            params![local_message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("outbox reject delete row: {e}")))?;
        tx.commit()
            .map_err(|e| Error::Storage(format!("outbox reject commit: {e}")))?;
        Ok(())
    }

    /// 自推送对账：服务端其实已收下（推送/同步先到），本地补记并清命令，同一事务。
    pub fn outbox_reconcile_sent(
        &self,
        uid: &str,
        local_message_id: u64,
        server_message_id: u64,
    ) -> Result<()> {
        let mut conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("outbox reconcile begin tx: {e}")))?;
        tx.execute(
            "UPDATE message SET server_message_id = ?1, status = 2, updated_at = ?2
             WHERE id = ?3",
            params![server_message_id as i64, now_ms, local_message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("outbox reconcile mark sent: {e}")))?;
        tx.execute(
            "DELETE FROM outbox WHERE message_id = ?1",
            params![local_message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("outbox reconcile delete row: {e}")))?;
        tx.commit()
            .map_err(|e| Error::Storage(format!("outbox reconcile commit: {e}")))?;
        Ok(())
    }

    /// 丢弃一条出站命令（本地消息已不存在、或被服务端拒绝）。
    pub fn outbox_drop(&self, uid: &str, local_message_id: u64) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        conn.execute(
            "DELETE FROM outbox WHERE message_id = ?1",
            params![local_message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("outbox drop: {e}")))?;
        Ok(())
    }

    /// 附件上传成功后回写最终 payload（含 file_id / 尺寸），保持行不动。
    /// 回写消息 content（不动 edited_at/status，避免误标「已编辑」）。
    ///
    /// 附件发送链路用：`process_outbound_file` 上传后才解码出 width/height、拿到
    /// file_id/thumbnail，组成最终 attachment_content 发往服务端。但发送端**本地行**
    /// 仍是入队时的初始 content（无尺寸），导致发送端自己的气泡读不到宽高、退化竖向
    /// 默认（接收端拿的是 wire content 所以正常）。发送成功后用最终 content 覆盖本地行。
    pub fn update_message_content_local(
        &self,
        uid: &str,
        message_id: u64,
        content: &str,
    ) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let updated = conn
            .execute(
                "UPDATE message SET content = ?1, updated_at = ?2 WHERE id = ?3",
                params![content, now_ms, message_id as i64],
            )
            .map_err(|e| Error::Storage(format!("update message content local: {e}")))?;
        if updated == 0 {
            return Err(Error::Storage(format!(
                "update message content failed: message.id={} not found",
                message_id
            )));
        }
        Ok(())
    }

    pub fn update_local_message_id(
        &self,
        uid: &str,
        message_id: u64,
        local_message_id: u64,
    ) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let updated = conn
            .execute(
                "UPDATE message
                 SET local_message_id = ?1, updated_at = ?2
                 WHERE id = ?3",
                params![local_message_id as i64, now_ms, message_id as i64],
            )
            .map_err(|e| Error::Storage(format!("update local_message_id: {e}")))?;
        if updated == 0 {
            return Err(Error::Storage(format!(
                "update local_message_id failed: message.id={} not found",
                message_id
            )));
        }
        Ok(())
    }

    pub fn get_local_message_id(&self, uid: &str, message_id: u64) -> Result<Option<u64>> {
        let conn = self.conn_for_user(uid)?;
        conn.query_row(
            "SELECT local_message_id FROM message WHERE id = ?1 LIMIT 1",
            params![message_id as i64],
            |row| Ok(row.get::<_, Option<i64>>(0)?.map(|v| v as u64)),
        )
        .optional()
        .map_err(|e| Error::Storage(format!("get local_message_id: {e}")))
        .map(|v| v.flatten())
    }

    pub fn update_message_status(&self, uid: &str, message_id: u64, status: i32) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        Self::update_status_on(&conn, message_id, status)
    }

    fn update_status_on(conn: &Connection, message_id: u64, status: i32) -> Result<()> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let updated = conn
            .execute(
                "UPDATE message
                 SET status = ?1, updated_at = ?2
                 WHERE id = ?3",
                params![status, now_ms, message_id as i64],
            )
            .map_err(|e| Error::Storage(format!("update message status: {e}")))?;
        if updated == 0 {
            return Err(Error::Storage(format!(
                "update message status failed: message.id={} not found",
                message_id
            )));
        }
        Ok(())
    }

    pub fn set_message_revoke(
        &self,
        uid: &str,
        message_id: u64,
        revoked: bool,
        revoker: Option<u64>,
    ) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        // 原消息本地不存在(新设备冷同步只带 revoke 记录不带原文)是常态,
        // 按 no-op 容忍——绝不能让它把 bootstrap sync 整条打断(会锁死收发)。
        let (channel_id, channel_type): (i64, i32) = match conn.query_row(
            "SELECT channel_id, channel_type FROM message WHERE id = ?1",
            params![message_id as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                tracing::debug!(
                    "set_message_revoke: message {} not in local store, skip",
                    message_id
                );
                return Ok(());
            }
            Err(e) => return Err(Error::Storage(format!("query message for revoke: {e}"))),
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        // 事实与"此前是否已撤回"都要在改写之前取：下面那条 UPDATE 会把 type 置 0。
        let facts = Self::load_revoked_message_facts(&conn, message_id as i64)?;
        let was_revoked = Self::is_message_already_revoked(&conn, message_id as i64)?;
        conn.execute(
            "INSERT INTO message_extra (
                message_id, channel_id, channel_type, revoke, revoker, extra_version
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(message_id) DO UPDATE SET
                revoke=excluded.revoke,
                revoker=excluded.revoker,
                extra_version=excluded.extra_version",
            params![
                message_id as i64,
                channel_id,
                channel_type,
                if revoked { 1 } else { 0 },
                revoker.map(|v| v as i64),
                now_ms
            ],
        )
        .map_err(|e| Error::Storage(format!("set message revoke: {e}")))?;
        if revoked {
            let updated = conn
                .execute(
                    "UPDATE message
                     SET type = 0, content = ?1, searchable_word = ?1, updated_at = ?2
                     WHERE id = ?3",
                    params!["消息已撤回", now_ms, message_id as i64],
                )
                .map_err(|e| Error::Storage(format!("update revoked message row: {e}")))?;
            if updated == 0 {
                return Err(Error::Storage(format!(
                    "set message revoke failed: message.id={} not found",
                    message_id
                )));
            }
            // 撤回的消息不再占未读角标。放在存储层而不是各个调用点：撤回有三条落地路径
            // （sync 的 deleted 实体、message_extra 实体、以及 extra 的实时投递），
            // 挂在调用点上迟早漏一条。
            if !was_revoked {
                if let Some(facts) = facts.as_ref() {
                    let uid_i64 = uid.parse::<i64>().unwrap_or_default();
                    Self::discount_unread_for_revoked_message(&conn, uid_i64, facts)?;
                }
            }
        }
        Ok(())
    }

    /// 本地删除消息：删掉 message 及其附属表（message_extra / message_reaction / mention / reminder）。
    /// 不会触达服务端；附件文件清理由调用方（FFI 层）负责。
    /// 返回被删除消息的 StoredMessage（用于上层 emit event 与附件 dir 定位）；找不到返回 None。
    pub fn delete_message_local(
        &self,
        uid: &str,
        message_id: u64,
    ) -> Result<Option<StoredMessage>> {
        let existing = self.get_message_by_id(uid, message_id)?;
        let Some(stored) = existing else {
            return Ok(None);
        };
        let mut conn = self.conn_for_user(uid)?;
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("delete_message_local begin tx: {e}")))?;
        tx.execute(
            "DELETE FROM message WHERE id = ?1",
            params![message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete_message_local message: {e}")))?;
        tx.execute(
            "DELETE FROM message_extra WHERE message_id = ?1",
            params![message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete_message_local message_extra: {e}")))?;
        tx.execute(
            "DELETE FROM message_reaction WHERE message_id = ?1",
            params![message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete_message_local message_reaction: {e}")))?;
        tx.execute(
            "DELETE FROM mention WHERE message_id = ?1",
            params![message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete_message_local mention: {e}")))?;
        tx.execute(
            "DELETE FROM reminder WHERE message_id = ?1",
            params![message_id as i64],
        )
        .map_err(|e| Error::Storage(format!("delete_message_local reminder: {e}")))?;
        tx.commit()
            .map_err(|e| Error::Storage(format!("delete_message_local commit: {e}")))?;
        Ok(Some(stored))
    }

    pub fn edit_message(
        &self,
        uid: &str,
        message_id: u64,
        content: &str,
        edited_at: i32,
    ) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let updated = conn
            .execute(
                "UPDATE message SET content = ?1, updated_at = ?2 WHERE id = ?3",
                params![content, now_ms, message_id as i64],
            )
            .map_err(|e| Error::Storage(format!("update message content: {e}")))?;
        if updated == 0 {
            return Err(Error::Storage(format!(
                "edit message failed: message.id={} not found",
                message_id
            )));
        }
        let (channel_id, channel_type): (i64, i32) = conn
            .query_row(
                "SELECT channel_id, channel_type FROM message WHERE id = ?1",
                params![message_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| Error::Storage(format!("query message for edit: {e}")))?;
        conn.execute(
            "INSERT INTO message_extra (
                message_id, channel_id, channel_type, content_edit, edited_at, extra_version
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(message_id) DO UPDATE SET
                content_edit=excluded.content_edit,
                edited_at=excluded.edited_at,
                extra_version=excluded.extra_version",
            params![
                message_id as i64,
                channel_id,
                channel_type,
                content,
                edited_at,
                now_ms
            ],
        )
        .map_err(|e| Error::Storage(format!("upsert message_extra edit: {e}")))?;
        Ok(())
    }

    pub fn set_message_pinned(&self, uid: &str, message_id: u64, is_pinned: bool) -> Result<()> {
        let conn = self.conn_for_user(uid)?;
        let (channel_id, channel_type): (i64, i32) = conn
            .query_row(
                "SELECT channel_id, channel_type FROM message WHERE id = ?1",
                params![message_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| Error::Storage(format!("query message for pin: {e}")))?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO message_extra (
                message_id, channel_id, channel_type, is_pinned, extra_version
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(message_id) DO UPDATE SET
                is_pinned=excluded.is_pinned,
                extra_version=excluded.extra_version",
            params![
                message_id as i64,
                channel_id,
                channel_type,
                if is_pinned { 1 } else { 0 },
                now_ms
            ],
        )
        .map_err(|e| Error::Storage(format!("set message pinned: {e}")))?;
        Ok(())
    }

    pub fn get_message_extra(
        &self,
        uid: &str,
        message_id: u64,
    ) -> Result<Option<StoredMessageExtra>> {
        let conn = self.conn_for_user(uid)?;
        conn.query_row(
            "SELECT message_id, channel_id, channel_type, readed, readed_count, unread_count, revoke,
                    revoker, extra_version, is_mutual_deleted, content_edit, edited_at, need_upload, is_pinned,
                    delivered, delivered_at
             FROM message_extra WHERE message_id = ?1",
            params![message_id as i64],
            |row| {
                Ok(StoredMessageExtra {
                    message_id: row.get::<_, i64>(0)? as u64,
                    channel_id: row.get::<_, i64>(1)? as u64,
                    channel_type: row.get::<_, i32>(2)?,
                    readed: row.get::<_, i32>(3)?,
                    readed_count: row.get::<_, i32>(4)?,
                    unread_count: row.get::<_, i32>(5)?,
                    revoke: row.get::<_, i16>(6)? != 0,
                    revoker: row.get::<_, Option<i64>>(7)?.map(|v| v as u64),
                    extra_version: row.get::<_, i64>(8)?,
                    is_mutual_deleted: row.get::<_, i16>(9)? != 0,
                    content_edit: row.get::<_, Option<String>>(10)?,
                    edited_at: row.get::<_, i32>(11)?,
                    need_upload: row.get::<_, i16>(12)? != 0,
                    is_pinned: row.get::<_, i32>(13)? != 0,
                    delivered: row.get::<_, i32>(14)? != 0,
                    delivered_at: row.get::<_, i64>(15)? as u64,
                })
            },
        )
        .optional()
        .map_err(|e| Error::Storage(format!("get message extra: {e}")))
    }

    /// Mark a message as delivered (only upgrades 0→1, never downgrades).
    /// Returns the local SQLite `message.id` when the row was actually updated.
    pub fn mark_message_delivered(
        &self,
        uid: &str,
        server_message_id: u64,
        delivered_at: u64,
    ) -> Result<Option<u64>> {
        let conn = self.conn_for_user(uid)?;
        Self::mark_delivery_row(&conn, server_message_id, delivered_at)
    }

    pub(crate) fn mark_delivery_batch(
        &self, uid: &str, rows: &[(u64, u64)],
    ) -> Result<Vec<Option<u64>>> {
        if rows.is_empty() || rows.len() > crate::timeline_batch::LIMIT {
            return Err(Error::InvalidState("invalid receipt batch size".into()));
        }
        if let [(id, at)] = rows {
            return self.mark_message_delivered(uid, *id, *at).map(|id| vec![id]);
        }
        let mut conn = self.conn_for_user(uid)?;
        let tx = conn.transaction()
            .map_err(|e| Error::Storage(format!("begin delivery batch: {e}")))?;
        let mut results = Vec::with_capacity(rows.len());
        for &(id, at) in rows {
            results.push(Self::mark_delivery_row(&tx, id, at)?);
        }
        tx.commit().map_err(|e| Error::Storage(format!("commit delivery batch: {e}")))?;
        Ok(results)
    }

    fn mark_delivery_row(
        conn: &Connection, server_message_id: u64, delivered_at: u64,
    ) -> Result<Option<u64>> {
        // Resolve local message_id from server_message_id
        let message_row: Option<(i64, i64, i32)> = Self::timeline_statement(conn,
                "SELECT id, channel_id, channel_type FROM message WHERE server_message_id = ?1 LIMIT 1")?.query_row(
                params![server_message_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("mark_delivered lookup: {e}")))?;
        let Some((message_id, channel_id, channel_type)) = message_row else {
            return Ok(None);
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        let updated = Self::timeline_statement(conn,
                "INSERT INTO message_extra (
                    message_id, channel_id, channel_type, delivered, delivered_at, extra_version
                 ) VALUES (?1, ?2, ?3, 1, ?4, ?5)
                 ON CONFLICT(message_id) DO UPDATE SET
                    delivered = 1,
                    delivered_at = excluded.delivered_at,
                    extra_version = excluded.extra_version
                 WHERE message_extra.delivered = 0")?.execute(
                params![
                    message_id,
                    channel_id,
                    channel_type,
                    delivered_at as i64,
                    now_ms
                ],
            )
            .map_err(|e| Error::Storage(format!("mark_delivered upsert: {e}")))?;
        Ok((updated > 0).then_some(message_id as u64))
    }

    /// 基于 read cursor 精确投影本地读状态：
    /// - message.pts <= last_read_pts 视为已读
    /// - message.pts > last_read_pts 且非自己发送 视为未读
    pub fn project_channel_read_cursor(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
        last_read_pts: u64,
    ) -> Result<()> {
        self.project_read_page(uid, &[(channel_id, channel_type, last_read_pts)])
    }

    pub(crate) fn project_read_page(&self, uid: &str, rows: &[(u64, i32, u64)]) -> Result<()> {
        let mut conn = self.conn_for_user(uid)?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let uid_num = uid.parse::<u64>().unwrap_or(0);
        let tx = conn
            .transaction()
            .map_err(|e| Error::Storage(format!("project channel cursor begin tx: {e}")))?;
        for &(channel_id, channel_type, last_read_pts) in rows {
            Self::apply_read_cursor(&tx, uid_num, now_ms, channel_id, channel_type, last_read_pts)?;
        }
        tx.commit()
            .map_err(|e| Error::Storage(format!("project channel cursor commit tx: {e}")))?;
        Ok(())
    }

    fn apply_read_cursor(
        tx: &rusqlite::Transaction<'_>, uid_num: u64, now_ms: i64,
        channel_id: u64, channel_type: i32, last_read_pts: u64,
    ) -> Result<()> {
        let existing_keep_pts: u64 = tx.prepare_cached("SELECT keep_pts
                 FROM channel_extra
                 WHERE channel_id = ?1 AND channel_type = ?2
                 LIMIT 1")
            .map_err(|e| Error::Storage(format!("prepare read projection: {e}")))?
            .query_row(
                params![channel_id as i64, channel_type],
                |r| Ok(r.get::<_, i64>(0)? as u64),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("project channel cursor query keep_pts: {e}")))?
            .unwrap_or(0);
        let effective_read_pts = existing_keep_pts.max(last_read_pts);

        if effective_read_pts == existing_keep_pts {
            return Ok(());
        }

        tx.prepare_cached("INSERT INTO channel_extra (
                channel_id, channel_type, browse_to, keep_pts, keep_offset_y,
                draft, draft_updated_at, version
            ) VALUES (?1, ?2, ?3, ?3, 0, '', 0, ?4)
            ON CONFLICT(channel_id, channel_type) DO UPDATE SET
                browse_to = MAX(channel_extra.browse_to, excluded.browse_to),
                keep_pts = MAX(channel_extra.keep_pts, excluded.keep_pts),
                version = excluded.version")
            .map_err(|e| Error::Storage(format!("prepare read projection: {e}")))?
            .execute(
            params![
                channel_id as i64,
                channel_type,
                effective_read_pts as i64,
                now_ms
            ],
        )
        .map_err(|e| Error::Storage(format!("project channel cursor upsert channel_extra: {e}")))?;

        tx.prepare_cached("INSERT INTO message_extra (
                message_id, channel_id, channel_type, readed, readed_count, unread_count, extra_version
            )
            SELECT
                m.id AS message_id,
                m.channel_id,
                m.channel_type,
                1 AS readed,
                1 AS readed_count,
                0 AS unread_count,
                ?5 AS extra_version
            FROM message m
            WHERE m.channel_id = ?1
              AND m.channel_type = ?2
              AND COALESCE(m.pts, 0) > ?3
              AND COALESCE(m.pts, 0) <= ?4
            ON CONFLICT(message_id) DO UPDATE SET
                readed = 1,
                readed_count = CASE
                    WHEN message_extra.readed_count < 1 THEN 1
                    ELSE message_extra.readed_count
                END,
                unread_count = 0,
                extra_version = excluded.extra_version")
            .map_err(|e| Error::Storage(format!("prepare read projection: {e}")))?
            .execute(
            params![
                channel_id as i64,
                channel_type,
                existing_keep_pts as i64,
                effective_read_pts as i64,
                now_ms
            ],
        )
        .map_err(|e| Error::Storage(format!("project channel cursor upsert message_extra: {e}")))?;

        let newly_read_unread_count: i64 = tx.prepare_cached("SELECT COUNT(1)
                 FROM message m
                 WHERE m.channel_id = ?1
                   AND m.channel_type = ?2
                   AND m.from_uid != ?3
                   AND COALESCE(m.pts, 0) > ?4
                   AND COALESCE(m.pts, 0) <= ?5")
            .map_err(|e| Error::Storage(format!("prepare read projection: {e}")))?
            .query_row(
                params![
                    channel_id as i64,
                    channel_type,
                    uid_num as i64,
                    existing_keep_pts as i64,
                    effective_read_pts as i64
                ],
                |r| r.get(0),
            )
            .map_err(|e| {
                Error::Storage(format!(
                    "project channel cursor query newly read count: {e}"
                ))
            })?;

        let existing_unread: Option<i64> = tx.prepare_cached("SELECT unread_count
                 FROM channel
                 WHERE channel_id = ?1
                 LIMIT 1")
            .map_err(|e| Error::Storage(format!("prepare read projection: {e}")))?
            .query_row(
                params![channel_id as i64],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map_err(|e| {
                Error::Storage(format!("project channel cursor query existing unread: {e}"))
            })?;

        // 会话行只能由 channel 实体同步创建（CLIENT_UI_SPEC §3.1：会话列表主数据源是
        // channel 表）。read cursor 是读状态的 projection（READ_STATUS_SPEC §6），不是会话
        // 的来源——这里曾是 `INSERT ... ON CONFLICT`，给尚无 channel 实体的频道凭空造出
        // 只有 id/type/unread 的裸行，列表上就是一条无名无头像的会话。
        //
        // 频道实体还没到就不投影 unread：读水位已经落在 channel_extra.keep_pts，实体到达时
        // upsert_channel 会带上服务端的 unread baseline，不丢状态。
        if let Some(current) = existing_unread {
            let unread_total = std::cmp::max(0, current.saturating_sub(newly_read_unread_count));
            tx.prepare_cached("UPDATE channel
                    SET unread_count = ?2,
                        updated_at = ?3
                  WHERE channel_id = ?1")
            .map_err(|e| Error::Storage(format!("prepare read projection: {e}")))?
            .execute(
                params![channel_id as i64, unread_total as i32, now_ms],
            )
            .map_err(|e| Error::Storage(format!("project channel cursor update channel: {e}")))?;
        }
        Ok(())
    }

    pub fn get_channel_unread_count(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
    ) -> Result<i32> {
        let conn = self.conn_for_user(uid)?;
        let mut query = Self::unread_query(&conn)?;
        Self::read_unread(&mut query, channel_id, channel_type)
    }

    fn unread_query(conn: &Connection) -> Result<rusqlite::CachedStatement<'_>> {
        // COALESCE short-circuits the fallback for a materialized channel.
        conn.prepare_cached(
            "SELECT COALESCE(
                 (SELECT unread_count FROM channel WHERE channel_id=?1 AND channel_type=?2),
                 (SELECT SUM(unread_count) FROM message_extra WHERE channel_id=?1 AND channel_type=?2),
                 0)"
        ).map_err(|e| Error::Storage(format!("prepare unread: {e}")))
    }

    fn read_unread(query: &mut rusqlite::CachedStatement<'_>, id: u64, kind: i32) -> Result<i32> {
        query.query_row(params![id as i64, kind], |r| r.get(0))
            .map_err(|e| Error::Storage(format!("read unread: {e}")))
    }

    pub fn count_materialized_unread(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
    ) -> Result<i32> {
        let conn = self.conn_for_user(uid)?;
        let uid_num = uid.parse::<u64>().unwrap_or(0);
        let keep_pts: i64 = conn
            .query_row(
                "SELECT keep_pts
                 FROM channel_extra
                 WHERE channel_id = ?1 AND channel_type = ?2
                 LIMIT 1",
                params![channel_id as i64, channel_type],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map_err(|e| Error::Storage(format!("query channel keep_pts: {e}")))?
            .unwrap_or(0);
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(1)
                 FROM message m
                 LEFT JOIN message_extra e ON e.message_id = m.id
                 WHERE m.channel_id = ?1
                   AND m.channel_type = ?2
                   AND m.from_uid != ?3
                   AND m.type != ?5
                   AND COALESCE(e.revoke, 0) = 0
                   AND COALESCE(m.pts, 0) > ?4",
                params![channel_id as i64, channel_type, uid_num as i64, keep_pts,
                    privchat_protocol::ContentMessageType::System.as_u32() as i32],
                |r| r.get(0),
            )
            .map_err(|e| Error::Storage(format!("count materialized unread: {e}")))?;
        Ok(count as i32)
    }

    pub fn get_total_unread_count(&self, uid: &str, exclude_muted: bool) -> Result<i32> {
        let conn = self.conn_for_user(uid)?;
        let sql = if exclude_muted {
            "SELECT COALESCE(SUM(unread_count), 0) FROM channel WHERE mute = 0"
        } else {
            "SELECT COALESCE(SUM(unread_count), 0) FROM channel"
        };
        let total: i64 = conn
            .query_row(sql, [], |r| r.get(0))
            .map_err(|e| Error::Storage(format!("get total unread count: {e}")))?;
        Ok(total as i32)
    }

    pub fn save_current_uid(&self, uid: &str) -> Result<()> {
        std::fs::write(self.current_user_file(), uid.as_bytes())
            .map_err(|e| Error::Storage(format!("write current uid: {e}")))?;
        Ok(())
    }

    pub fn load_current_uid(&self) -> Result<Option<String>> {
        let path = self.current_user_file();
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| Error::Storage(format!("read current uid: {e}")))?;
        let uid = raw.trim();
        if uid.is_empty() {
            Ok(None)
        } else {
            Ok(Some(uid.to_string()))
        }
    }

    pub fn clear_current_uid(&self) -> Result<()> {
        let path = self.current_user_file();
        if path.exists() {
            std::fs::remove_file(path)
                .map_err(|e| Error::Storage(format!("clear current uid: {e}")))?;
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn wipe_user_full(&self, uid: &str) -> Result<()> {
        if let Ok(mut guard) = self.account_dbs.lock() {
            let _ = guard.remove(uid);
        }
        let paths = self.storage_paths(uid);
        if paths.user_root.exists() {
            std::fs::remove_dir_all(&paths.user_root)
                .map_err(|e| Error::Storage(format!("remove user dir: {e}")))?;
        }
        let global_db = self.open_global_db()?;
        let accounts = global_db
            .open_tree(GLOBAL_TREE_ACCOUNTS)
            .map_err(|e| Error::Storage(format!("open accounts tree: {e}")))?;
        accounts
            .remove(Self::k_acct_last_login(uid).as_bytes())
            .map_err(|e| Error::Storage(format!("remove account last_login_at: {e}")))?;
        accounts
            .remove(Self::k_acct_created_at(uid).as_bytes())
            .map_err(|e| Error::Storage(format!("remove account created_at: {e}")))?;
        if let Some(active_uid) = get_string(&accounts, K_ACTIVE_UID)? {
            if active_uid == uid {
                accounts
                    .remove(K_ACTIVE_UID)
                    .map_err(|e| Error::Storage(format!("remove active uid: {e}")))?;
            }
        }
        global_db
            .flush()
            .map_err(|e| Error::Storage(format!("flush global db: {e}")))?;
        if self
            .load_current_uid()?
            .as_ref()
            .map(|v| v == uid)
            .unwrap_or(false)
        {
            self.clear_current_uid()?;
        }
        Ok(())
    }

    /// The send time to persist, in milliseconds.
    ///
    /// Guards the one thing a caller can get wrong here that no reader can
    /// detect afterwards: a seconds-resolution value. The wire carries both —
    /// `PushMessageRequest.timestamp` is a u32 of seconds (a millisecond epoch
    /// does not fit in u32 at all), while history and sync carry milliseconds —
    /// and a seconds value stored as milliseconds lands in 1970, which puts a
    /// message received today before the entire conversation. The threshold is
    /// 10^11 ms = 1973: every real millisecond timestamp is above it and every
    /// plausible seconds one is below.
    fn sent_at_ms(timestamp: i64, fallback_ms: i64) -> i64 {
        const MIN_PLAUSIBLE_MS: i64 = 100_000_000_000;
        match timestamp {
            t if t >= MIN_PLAUSIBLE_MS => t,
            t if t > 0 => t.saturating_mul(1_000),
            // No usable time at all: local arrival is a worse answer than the
            // real one, but a far better one than 1970.
            _ => fallback_ms,
        }
    }

    /// 仅 crate 内可见：测试要用外部连接打开这个加密库（例如装一个
    /// 故意让事务失败的 trigger）。派生规则本身不变。
    pub(crate) fn derive_encryption_key(uid: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"privchat_sdk_encryption_key_v1");
        hasher.update(uid.as_bytes());
        let result = hasher.finalize();
        hex::encode(result)
    }

    /// Only called by the single storage writer after successful timeline commit.
    /// Keep a bounded window of committed out-of-order pushes. A larger hole
    /// leaves server > local for the existing difference repair path.
    pub(crate) fn checkpoint_live(&self, uid: &str, rows: Vec<(u64, i32, u64)>) -> Result<()> {
        use std::collections::{BTreeMap, BTreeSet};
        if rows.is_empty() {
            return Ok(());
        }
        let tree = self.account_tree(uid, ACCOUNT_TREE_KV)?;
        let mut channels = BTreeMap::<_, BTreeSet<_>>::new();
        for (id, kind, pts) in rows {
            channels.entry((id, kind)).or_default().insert(pts);
        }
        let mut writes = sled::Batch::default();
        let mut changed = false;
        for ((id, kind), mut pts) in channels {
            let local = crate::State::resume_channel_pts_key(id, kind);
            let server = crate::State::server_pts_key(id, kind);
            let pending = format!("__live_pts_v1__:{kind}:{id}");
            let previous = Self::read_channel_pts(&tree, &local)?.unwrap_or(0);
            let observed = Self::read_channel_pts(&tree, &server)?.unwrap_or(0);
            let saved = tree.get(pending.as_bytes())
                .map_err(|e| Error::Storage(format!("read live PTS: {e}")))?;
            if let Some(bytes) = saved.as_ref() {
                // Hints are optional. Never trust a malformed or oversized window.
                if bytes.len() <= 64 * 8 && bytes.len() % 8 == 0 {
                    pts.extend(bytes.chunks_exact(8).map(|b| u64::from_be_bytes(b.try_into().unwrap())));
                }
            }
            let mut through = previous;
            let mut head = observed.max(previous);
            let mut future = Vec::new();
            for point in pts {
                head = head.max(point);
                if through.checked_add(1) == Some(point) {
                    through = point;
                } else if point > through && point - through <= 64 {
                    future.extend_from_slice(&point.to_be_bytes());
                }
            }
            if through > previous {
                writes.insert(local.as_bytes(), through.to_string().into_bytes());
                changed = true;
            }
            if head > observed {
                writes.insert(server.as_bytes(), head.to_string().into_bytes());
                changed = true;
            }
            if saved.as_deref().unwrap_or_default() != future.as_slice() {
                if future.is_empty() {
                    writes.remove(pending.as_bytes());
                } else {
                    writes.insert(pending.as_bytes(), future);
                }
                changed = true;
            }
        }
        if changed {
            tree.apply_batch(writes).map_err(|e| Error::Storage(format!("checkpoint live PTS: {e}")))?;
        }
        Ok(())
    }

    fn read_channel_pts(tree: &sled::Tree, key: &str) -> Result<Option<u64>> {
        let Some(bytes) = tree.get(key.as_bytes())
            .map_err(|e| Error::Storage(format!("read channel PTS: {e}")))? else {
            return Ok(None);
        };
        std::str::from_utf8(&bytes).ok().and_then(|s| s.trim().parse().ok())
            .map(Some).ok_or_else(|| Error::Storage("invalid channel PTS".into()))
    }

    // No remote fetches, projection repair or thumbnail work on a list read.
    pub(crate) fn read_local_channels(
        &self, uid: &str, keys: Vec<(u64, i32)>, limit: usize,
    ) -> Result<Vec<crate::LocalChannelRead>> {
        let tree = self.account_tree(uid, ACCOUNT_TREE_KV)?;
        // Return the cached connection before list_messages checks it out.
        let counts = {
            let conn = self.conn_for_user(uid)?;
            let mut query = Self::unread_query(&conn)?;
            keys.iter().map(|&(id, kind)| Self::read_unread(&mut query, id, kind))
                .collect::<Result<Vec<_>>>()?
        };
        keys.into_iter().zip(counts).map(|((id, kind), unread)| {
            let state = crate::ChannelSyncSnapshot {
                local_pts: Self::read_channel_pts(&tree, &crate::State::resume_channel_pts_key(id, kind))?.unwrap_or(0),
                server_pts: Self::read_channel_pts(&tree, &crate::State::server_pts_key(id, kind))?,
                unread,
            };
            let messages = if limit == 0 { Vec::new() } else {
                self.list_messages(uid, id, kind, limit, 0)?
            };
            Ok(crate::LocalChannelRead { id, kind, state, messages })
        }).collect()
    }

    pub(crate) fn channel_snapshot(&self, uid: &str, id: u64, kind: i32) -> Result<crate::ChannelSyncSnapshot> {
        let tree = self.account_tree(uid, ACCOUNT_TREE_KV)?;
        Ok(crate::ChannelSyncSnapshot {
            local_pts: Self::read_channel_pts(&tree, &crate::State::resume_channel_pts_key(id, kind))?.unwrap_or(0),
            server_pts: Self::read_channel_pts(&tree, &crate::State::server_pts_key(id, kind))?,
            unread: self.get_channel_unread_count(uid, id, kind)?,
        })
    }

    // One storage actor turn per page. Fresh pages publish only actual remote
    // observations. Cached pages revalidate through the first deferred gap.
    pub(crate) fn observe_page(
        &self, uid: &str, mut page: Vec<crate::AntiEntropyObservation>, cached: bool, budget: usize,
    ) -> Result<Vec<crate::AntiEntropyObservation>> {
        let tree = self.account_tree(uid, ACCOUNT_TREE_KV)?;
        let mut writes = sled::Batch::default();
        let mut changed = false;
        let mut stale = 0;
        for row in &mut page {
            let (id, kind) = row.key;
            row.local_pts = Self::read_channel_pts(&tree, &crate::State::resume_channel_pts_key(id, kind))?.unwrap_or(0);
            let Some(head) = row.server_pts else { continue };
            let key = crate::State::server_pts_key(id, kind);
            let previous = Self::read_channel_pts(&tree, &key)?;
            if cached {
                let latest = head.max(previous.unwrap_or(0));
                row.server_pts = Some(latest);
                if latest > row.local_pts {
                    stale += 1;
                    if stale > budget { break; }
                }
            } else if previous != Some(head) {
                writes.insert(key.into_bytes(), head.to_string().into_bytes());
                changed = true;
            }
        }
        if changed {
            tree.apply_batch(writes).map_err(|e| Error::Storage(format!("store server heads: {e}")))?;
        }
        Ok(page)
    }

    // A fresh remote head covered by the local read cursor proves the
    // cold-start badge obsolete, even before its first message is materialized.
    // Never infer coverage from a missing head, cached page or partial history.
    pub(crate) fn clear_covered_bootstrap_badges(
        &self, uid: &str, page: &[crate::AntiEntropyObservation],
    ) -> Result<Vec<(u64, i32)>> {
        let mut conn = self.conn_for_user(uid)?;
        let tx = conn.transaction()
            .map_err(|e| Error::Storage(format!("begin bootstrap badges: {e}")))?;
        let mut changed = Vec::new();
        {
            let mut update = Self::timeline_statement(&tx,
                "UPDATE channel SET unread_count=0
                 WHERE channel_id=?1 AND channel_type=?2 AND unread_count>0
                   AND COALESCE(is_deleted,0)=0
                   AND EXISTS (SELECT 1 FROM channel_extra
                         WHERE channel_id=?1 AND channel_type=?2 AND keep_pts>=?3)
                   AND NOT EXISTS (SELECT 1 FROM message
                         WHERE channel_id=?1 AND channel_type=?2 AND pts>?3)")?;
            for row in page {
                let Some(head) = row.server_pts.filter(|p| *p > 0 && *p <= i64::MAX as u64) else { continue };
                if row.local_pts != 0 { continue; }
                let (id, kind) = row.key;
                if update.execute(params![id as i64, kind, head as i64])
                    .map_err(|e| Error::Storage(format!("clear bootstrap badge: {e}")))? != 0 {
                    changed.push(row.key);
                }
            }
        }
        tx.commit().map_err(|e| Error::Storage(format!("commit bootstrap badges: {e}")))?;
        Ok(changed)
    }

    // Called only by the storage actor. Do not replace preview, preferences
    // or entity version when projecting the committed timeline.
    pub(crate) fn reconcile_difference_unread(&self, uid: &str, id: u64, kind: i32) -> Result<bool> {
        if self.covered_zero(uid, id, kind)? {
            return Ok(false);
        }
        let Some(channel) = self.get_channel_by_id(uid, id)? else {
            return Ok(false);
        };
        let max = self.max_message_pts(uid, id, kind)?;
        if max == 0 {
            return Ok(false);
        }
        let keep = self.get_channel_extra(uid, id, kind)?.map_or(0, |extra| extra.keep_pts);
        // A partial timeline is only a lower bound for unread.
        let unread = if keep >= max {
            0
        } else {
            channel.unread_count.max(self.count_materialized_unread(uid, id, kind)?)
        };
        if unread == channel.unread_count {
            return Ok(false);
        }
        let conn = self.conn_for_user(uid)?;
        let changed = Self::timeline_statement(&conn,
            "UPDATE channel SET unread_count=?3, updated_at=?4 WHERE channel_id=?1 AND channel_type=?2")?
            .execute(params![id as i64, kind, unread, chrono::Utc::now().timestamp_millis()])
            .map_err(|e| Error::Storage(format!("difference unread: {e}")))?;
        if changed != 1 {
            return Err(Error::Storage("difference channel changed".into()));
        }
        Ok(true)
    }

    pub(crate) fn covered_zero(&self, uid: &str, id: u64, kind: i32) -> Result<bool> {
        let conn = self.conn_for_user(uid)?;
        let mut stmt = conn.prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM channel c JOIN channel_extra e
                 ON e.channel_id=c.channel_id AND e.channel_type=c.channel_type
                 WHERE c.channel_id=?1 AND c.channel_type=?2 AND c.unread_count=0
                 AND COALESCE(c.is_deleted,0)=0 AND e.keep_pts >= (
                     SELECT MAX(pts) FROM message WHERE channel_id=?1 AND channel_type=?2
                 )
             )"
        ).map_err(|e| Error::Storage(format!("prepare covered unread: {e}")))?;
        stmt.query_row(params![id as i64, kind], |r| r.get(0))
            .map_err(|e| Error::Storage(format!("read covered unread: {e}")))
    }

    pub fn kv_put(&self, uid: &str, key: &str, value: &[u8]) -> Result<()> {
        let tree = self.account_tree(uid, ACCOUNT_TREE_KV)?;
        tree.insert(key.as_bytes(), value)
            .map_err(|e| Error::Storage(format!("sled kv put: {e}")))?;
        Ok(())
    }

    pub fn kv_get(&self, uid: &str, key: &str) -> Result<Option<Vec<u8>>> {
        let tree = self.account_tree(uid, ACCOUNT_TREE_KV)?;
        let v = tree
            .get(key.as_bytes())
            .map_err(|e| Error::Storage(format!("sled kv get: {e}")))?;
        Ok(v.map(|x| x.to_vec()))
    }

    pub fn kv_delete(&self, uid: &str, key: &str) -> Result<()> {
        let tree = self.account_tree(uid, ACCOUNT_TREE_KV)?;
        tree.remove(key.as_bytes())
            .map_err(|e| Error::Storage(format!("sled kv delete: {e}")))?;
        Ok(())
    }

    fn pending_timeline_mutation_key(mutation: &PendingTimelineMutation) -> String {
        format!(
            "{PENDING_TIMELINE_MUTATION_PREFIX}:{}:{:020}:{:020}:{:020}",
            mutation.channel_type,
            mutation.channel_id,
            mutation.target_server_message_id,
            mutation.event_id
        )
    }

    fn pending_timeline_mutation_prefix(
        channel_id: u64,
        channel_type: i32,
        target_server_message_id: u64,
    ) -> String {
        format!(
            "{PENDING_TIMELINE_MUTATION_PREFIX}:{channel_type}:{channel_id:020}:{target_server_message_id:020}:"
        )
    }

    fn encode_pending_timeline_mutation(mutation: &PendingTimelineMutation) -> Vec<u8> {
        let mut value = Vec::with_capacity(17 + mutation.canonical_event.len());
        value.push(1);
        value.extend_from_slice(&mutation.event_id.to_be_bytes());
        value.extend_from_slice(&mutation.pts.to_be_bytes());
        value.extend_from_slice(&mutation.canonical_event);
        value
    }

    fn decode_pending_timeline_mutation(
        channel_id: u64,
        channel_type: i32,
        target_server_message_id: u64,
        value: &[u8],
    ) -> Result<PendingTimelineMutation> {
        if value.len() < 18 || value[0] != 1 {
            return Err(Error::Storage(
                "invalid pending timeline mutation record".to_string(),
            ));
        }
        let event_id = u64::from_be_bytes(value[1..9].try_into().map_err(|_| {
            Error::Storage("invalid pending timeline mutation event_id".to_string())
        })?);
        let pts =
            u64::from_be_bytes(value[9..17].try_into().map_err(|_| {
                Error::Storage("invalid pending timeline mutation pts".to_string())
            })?);
        Ok(PendingTimelineMutation {
            channel_id,
            channel_type,
            target_server_message_id,
            event_id,
            pts,
            canonical_event: value[17..].to_vec(),
        })
    }

    pub fn put_pending_timeline_mutation(
        &self,
        uid: &str,
        mutation: &PendingTimelineMutation,
    ) -> Result<()> {
        let tree = self.account_tree(uid, ACCOUNT_TREE_KV)?;
        tree.insert(
            Self::pending_timeline_mutation_key(mutation).as_bytes(),
            Self::encode_pending_timeline_mutation(mutation),
        )
        .map_err(|e| Error::Storage(format!("put pending timeline mutation: {e}")))?;
        tree.flush()
            .map_err(|e| Error::Storage(format!("flush pending timeline mutation: {e}")))?;
        Ok(())
    }

    pub fn list_pending_timeline_mutations(
        &self,
        uid: &str,
        channel_id: u64,
        channel_type: i32,
        target_server_message_id: u64,
    ) -> Result<Vec<PendingTimelineMutation>> {
        let tree = self.account_tree(uid, ACCOUNT_TREE_KV)?;
        let prefix = Self::pending_timeline_mutation_prefix(
            channel_id,
            channel_type,
            target_server_message_id,
        );
        let mut rows = Vec::new();
        let mut corrupt_keys = Vec::new();
        for entry in tree.scan_prefix(prefix.as_bytes()) {
            let (key, value) = entry
                .map_err(|e| Error::Storage(format!("scan pending timeline mutation: {e}")))?;
            match Self::decode_pending_timeline_mutation(
                channel_id,
                channel_type,
                target_server_message_id,
                value.as_ref(),
            ) {
                Ok(row) => rows.push(row),
                Err(_) => corrupt_keys.push(key),
            }
        }
        for key in corrupt_keys {
            let _ = tree.remove(key);
        }
        rows.sort_by_key(|row| (row.pts, row.event_id));
        Ok(rows)
    }

    pub fn delete_pending_timeline_mutation(
        &self,
        uid: &str,
        mutation: &PendingTimelineMutation,
    ) -> Result<()> {
        let tree = self.account_tree(uid, ACCOUNT_TREE_KV)?;
        tree.remove(Self::pending_timeline_mutation_key(mutation).as_bytes())
            .map_err(|e| Error::Storage(format!("delete pending timeline mutation: {e}")))?;
        tree.flush()
            .map_err(|e| Error::Storage(format!("flush pending timeline mutation delete: {e}")))?;
        Ok(())
    }

    fn open_db(path: &Path) -> Result<sled::Db> {
        sled::open(path)
            .map_err(|e| Error::Storage(format!("open sled db {}: {e}", path.display())))
    }

    /// 旧 sled 出站队列的读写口 —— **只给测试造旧数据用**。
    ///
    /// 生产代码里已经没有这条路了：命令都在 SQLite `outbox`，升级后唯一还会
    /// 碰 sled 队列的是 `migrate_sled_queues_into_outbox`，而它直接开 db 文件，
    /// 不经过这里。把这几个方法留在 `LocalStore` 的公开表面上，等于给新代码留
    /// 了一条「再写一次旧队列」的入口——那正是一个数据库两套真相的老问题。
    #[cfg(test)]
    pub(crate) fn test_seed_legacy_queue(
        &self,
        uid: &str,
        kind: LegacyQueueKind,
        message_id: u64,
        payload: &[u8],
    ) -> Result<()> {
        let paths = self.ensure_user_storage(uid)?;
        let db = Self::open_db(self.legacy_queue_path(&paths, kind))?;
        db.insert(message_id.to_be_bytes(), payload)
            .map_err(|e| Error::Storage(format!("seed legacy queue: {e}")))?;
        db.flush()
            .map_err(|e| Error::Storage(format!("seed legacy queue flush: {e}")))?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn test_legacy_queue_len(&self, uid: &str, kind: LegacyQueueKind) -> Result<usize> {
        let paths = self.ensure_user_storage(uid)?;
        let path = self.legacy_queue_path(&paths, kind);
        if !path.exists() {
            return Ok(0);
        }
        Ok(Self::open_db(path)?.len())
    }

    #[cfg(test)]
    fn legacy_queue_path<'a>(&self, paths: &'a StoragePaths, kind: LegacyQueueKind) -> &'a Path {
        match kind {
            LegacyQueueKind::Normal => paths.normal_queue_path.as_path(),
            LegacyQueueKind::File => paths
                .file_queue_paths
                .first()
                .expect("legacy file queue path"),
        }
    }
}

/// 旧队列种类，仅测试用（见 `test_seed_legacy_queue`）。
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum LegacyQueueKind {
    Normal,
    File,
}

#[cfg(test)]
mod tests {
    use super::{
        get_string, resolve_group_member_display_name, LegacyQueueKind, LocalStore,
        GLOBAL_TREE_ACCOUNTS, K_ACTIVE_UID,
    };
    use crate::{
        LoginResult, NewMessage, PendingTimelineMutation, UpsertChannelExtraInput,
        UpsertChannelInput, UpsertGroupInput, UpsertGroupMemberInput, UpsertRemoteMessageInput,
        UpsertUserInput,
    };
    use rand::RngCore;
    use rusqlite::params;
    use rusqlite::Connection;

    fn test_store() -> LocalStore {
        let mut rand_bytes = [0u8; 6];
        rand::thread_rng().fill_bytes(&mut rand_bytes);
        let dir = std::env::temp_dir().join(format!(
            "privchat-rust-test-{}-{}",
            chrono::Utc::now().timestamp_micros(),
            hex::encode(rand_bytes)
        ));
        LocalStore::open_at(dir).expect("open test store")
    }

    #[test]
    fn entity_batches_preserve_versions_and_rollback_on_late_errors() {
        let store = test_store();
        let uid = "10101";
        let group = |group_id, version| crate::UpsertGroupInput {
            group_id, version, name: Some(format!("g{version}")), avatar: String::new(),
            owner_id: None, is_dismissed: false, member_count: None, created_at: 1, updated_at: 2,
        };
        let channel = |channel_id, version| crate::UpsertChannelInput {
            channel_id, version, channel_type: 2, channel_name: format!("c{version}"),
            channel_remark: String::new(), avatar: String::new(), unread_count: 1, top: 0,
            mute: 0, last_msg_timestamp: 1, last_local_message_id: 1,
            last_msg_content: String::new(), peer_user_id: None,
        };
        store.upsert_group_batch(uid, &[group(1, 4), group(1, 2)]).unwrap();
        store.upsert_channel_batch(uid, &[channel(1, 4), channel(1, 2)]).unwrap();
        let mut ids = vec![2; 200];
        ids.extend([1, 1]);
        assert_eq!(store.visible_channel_ids(uid, &ids).unwrap(), [1].into_iter().collect());
        assert!(store.visible_channel_ids(uid, &[]).unwrap().is_empty());
        store.conn_for_user(uid).unwrap().execute_batch(
            r#"CREATE TEMP TRIGGER fail_group BEFORE INSERT ON "group"
               WHEN NEW.group_id=3 BEGIN SELECT RAISE(ABORT,'injected'); END;
               CREATE TEMP TRIGGER fail_channel BEFORE INSERT ON channel
               WHEN NEW.channel_id=3 BEGIN SELECT RAISE(ABORT,'injected'); END;"#
        ).unwrap();
        assert!(store.upsert_group_batch(uid, &[group(1, 8), group(3, 1)]).is_err());
        assert!(store.upsert_channel_batch(uid, &[channel(1, 8), channel(3, 1)]).is_err());
        assert_eq!(store.get_group_by_id(uid, 1).unwrap().unwrap().version, 4);
        assert_eq!(store.get_channel_by_id(uid, 1).unwrap().unwrap().version, 4);
    }

    /// 移动端 sled 不自己刷盘：没有这条线程，写进去的数据在 App 被杀时全丢
    /// （同步水位、频道 pts、首屏 hydrated 标记——每次冷启动都当新设备重来）。
    /// 用关掉自动刷盘的库模拟 iOS/Android：不手动 flush，等一个周期后应已无积压。
    #[test]
    fn periodic_flusher_persists_writes_sled_would_not_flush() {
        let store = test_store();
        let db = sled::Config::new()
            .path(store.base_dir().join("no-auto-flush.kv"))
            .flush_every_ms(None)
            .open()
            .expect("open sled without auto flush");
        store
            .account_dbs
            .lock()
            .unwrap()
            .insert("u1".to_string(), db.clone());
        store
            .spawn_periodic_flusher(std::time::Duration::from_millis(20))
            .expect("spawn flusher");

        db.open_tree("kv")
            .unwrap()
            .insert(b"__hist_hydrated__:1:75", b"{\"hydrated\":true}".to_vec())
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        assert_eq!(db.flush().unwrap(), 0, "write still pending after the flush period");
    }

    /// 退出登录不是注销账号：凭证清掉了，bootstrap 水位必须还读得出来。
    ///
    /// 这条水位决定下次登录走增量还是全量。它一直单独存在 META 树里、`clear_session`
    /// 也从不删它，可唯一的读法要求 access_token 还在——于是退出后它就"消失"了，
    /// 同一个账号重新登录被当成没同步过，750 人的群连同 761 个会话重跑一遍全量，
    /// 用户盯着「数据初始化中」十几秒。真机实测 15.9s，修完 0.5s。
    #[test]
    fn logging_out_keeps_the_bootstrap_watermark() {
        let store = test_store();
        let uid = "100000156";
        store
            .save_login(
                uid,
                &LoginResult {
                    user_id: 100_000_156,
                    token: "token".to_string(),
                    device_id: "device".to_string(),
                    refresh_token: None,
                    expires_at: 0,
                },
            )
            .expect("save login");
        store
            .set_bootstrap_completed(uid, true)
            .expect("mark bootstrap completed");

        store.clear_session(uid).expect("logout clears credentials");

        // 凭证没了（这正是退出登录该做的）……
        assert!(
            store.load_session(uid).expect("load session").is_none(),
            "logout must drop the credentials",
        );
        // ……但水位还在，所以再登录只做增量。
        assert!(
            store
                .load_bootstrap_completed(uid)
                .expect("load bootstrap watermark"),
            "logout must not look like a fresh account",
        );
    }

    /// DM 标题**任何情况下不得回退到 uid**
    /// （spec CLIENT_GLOBAL_STATE_AND_IDENTITY_STORE_SPEC §27.5）。
    ///
    /// 2026-08-08 生产反馈：邀请码注册的新用户进主界面，和邀请人的会话标题是一串
    /// `100000007`。链路是——补全链绑定邀请码时服务端才建好友和 DM，欢迎消息先于对端
    /// user 实体到达，本地会话行由这条消息就地建出来，名字位置被填进了 uid。
    /// 服务端其实是按约定发空串的（"宁可显示加载中也不显示一串数字"），是客户端自己
    /// 一层层把 uid 补了回去。
    #[test]
    fn a_dm_without_a_known_peer_shows_no_name_rather_than_the_uid() {
        let store = test_store();
        let uid = "100000200";
        // 对端 user 实体还没同步到本地——这正是新注册用户进主界面那一刻的状态。
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 4381,
                    channel_type: 1,
                    channel_name: String::new(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 1,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 1,
                    last_local_message_id: 1,
                    last_msg_content: "hi".to_string(),
                    version: 1,
                    peer_user_id: Some(100_000_007),
                },
            )
            .expect("upsert channel");

        // 名字算不出来 → **这一行根本不发布**（发布屏障）。
        // 原来是发布一个空名字行让 UI 显示「加载中」；现在等定向补齐到位后
        // 带着完整标题一次性出现。无论哪种形态，对端 uid 都绝不会出现在标题里。
        let listed = store.list_channels(uid, 10, 0).expect("list channels");
        assert!(
            listed.iter().all(|c| c.channel_id != 4381),
            "对端未知的 DM 不该发布；曾经这里返回空壳行"
        );
        assert!(
            listed.iter().all(|c| !c.channel_name.contains("100000007")),
            "对端 uid 绝不能出现在任何标题里"
        );
        // 未就绪的行要能被计数，UI 据此显示全局同步提示（spec §6）。
        assert_eq!(store.unresolved_conversation_count(uid).expect("count"), 1);
    }

    /// 对端 user 实体一到，标题立刻是真名——不需要重启，也不需要额外的全量同步。
    #[test]
    fn the_dm_title_becomes_the_real_name_once_the_peer_lands() {
        let store = test_store();
        let uid = "100000200";
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 4381,
                    channel_type: 1,
                    channel_name: String::new(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 1,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 1,
                    last_local_message_id: 1,
                    last_msg_content: "hi".to_string(),
                    version: 1,
                    peer_user_id: Some(100_000_007),
                },
            )
            .expect("upsert channel");
        store
            .upsert_user(
                uid,
                &UpsertUserInput {
                    user_id: 100_000_007,
                    username: Some("fujie95".to_string()),
                    nickname: Some("福姐九五".to_string()),
                    alias: None,
                    avatar: Some(String::new()),
                    user_type: 0,
                    is_deleted: false,
                    channel_id: String::new(),
                    version: 1,
                    updated_at: 1,
                },
            )
            .expect("upsert user");

        let listed = store.list_channels(uid, 10, 0).expect("list channels");
        let dm = listed
            .iter()
            .find(|c| c.channel_id == 4381)
            .expect("dm row");
        assert_eq!(dm.channel_name, "福姐九五");
    }

    /// 存量脏数据：老版本把对端 uid 写进了 `channel_name`。
    /// 它只能用来**反推对端身份**去 JOIN，绝不能当名字显示。
    #[test]
    fn a_legacy_row_with_a_uid_in_the_name_column_still_never_shows_it() {
        let store = test_store();
        let uid = "100000200";
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 4382,
                    channel_type: 1,
                    // 老版本的写法：uid 当名字
                    channel_name: "100000007".to_string(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 0,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 1,
                    last_local_message_id: 1,
                    last_msg_content: String::new(),
                    version: 1,
                    peer_user_id: None,
                },
            )
            .expect("upsert channel");

        // 存量 uid 名字当成「没有名字」——名字算不出来的 DM **不发布**
        // （发布屏障，见 list_channels 的 WHERE），而不是给 UI 一个空壳行去显示「加载中」。
        let before = store.list_channels(uid, 10, 0).expect("list channels");
        assert!(
            before.iter().all(|c| c.channel_id != 4382),
            "标题算不出来的 DM 不该出现在列表里"
        );

        // 但它仍然要能反推出对端，等 user 实体到了标题就对了。
        store
            .upsert_user(
                uid,
                &UpsertUserInput {
                    user_id: 100_000_007,
                    username: Some("fujie95".to_string()),
                    nickname: Some("福姐九五".to_string()),
                    alias: None,
                    avatar: Some(String::new()),
                    user_type: 0,
                    is_deleted: false,
                    channel_id: String::new(),
                    version: 1,
                    updated_at: 1,
                },
            )
            .expect("upsert user");
        let after = store.list_channels(uid, 10, 0).expect("list channels");
        let dm = after.iter().find(|c| c.channel_id == 4382).expect("dm row");
        assert_eq!(dm.channel_name, "福姐九五", "存量行也要能自愈");
    }

    #[test]
    fn group_member_display_name_uses_the_frozen_priority() {
        assert_eq!(
            resolve_group_member_display_name(
                Some(" group alias "),
                Some("user alias"),
                Some("nickname"),
                Some("username"),
                7,
            ),
            "group alias"
        );
        assert_eq!(
            resolve_group_member_display_name(
                None,
                Some("user alias"),
                Some("nickname"),
                Some("username"),
                7,
            ),
            "user alias"
        );
        assert_eq!(
            resolve_group_member_display_name(None, None, Some("nickname"), None, 7),
            "nickname"
        );
        assert_eq!(
            resolve_group_member_display_name(None, None, None, Some("username"), 7),
            "username"
        );
        assert_eq!(
            resolve_group_member_display_name(None, None, None, None, 7),
            "7"
        );
    }

    #[test]
    fn force_set_user_avatar_cache_bypasses_avatar_gate() {
        // CLIENT_GLOBAL_STATE §4.3 P2：自己上传头像后，SDK user 行 avatar 列可能还没同步到
        // 新 url ⇒ 门控版 set_user_avatar_cache 不写；force 版必须强制写三列。
        let store = test_store();
        let uid = "30001";
        let user_id = 42u64;
        store
            .upsert_user(
                uid,
                &crate::UpsertUserInput {
                    user_id,
                    username: Some("self".to_string()),
                    nickname: Some("Self".to_string()),
                    alias: None,
                    avatar: Some("https://cdn/old.png".to_string()),
                    user_type: 0,
                    is_deleted: false,
                    channel_id: "c-self".to_string(),
                    version: 1,
                    updated_at: 1,
                },
            )
            .expect("upsert user");

        // 门控版：avatar 列 != new_url ⇒ 不写（这正是自己上传后 ensure 失效的根因）。
        let gated = store
            .set_user_avatar_cache(
                uid,
                user_id,
                "https://cdn/new.png",
                "/root/avatars/users/42.img",
            )
            .expect("gated set");
        assert!(!gated, "gated set 应因 avatar 列不匹配而不写");

        // 强制版：显式命令，avatar / avatar_local_path / avatar_cached_url 三列一起对齐。
        let forced = store
            .force_set_user_avatar_cache(
                uid,
                user_id,
                "https://cdn/new.png",
                "/root/avatars/users/42.img",
            )
            .expect("force set");
        assert!(forced, "force set 应写入");

        let cache = store
            .get_user_avatar_cache(uid, user_id)
            .expect("get cache")
            .expect("row exists");
        assert_eq!(cache.avatar_cached_url, "https://cdn/new.png");
        assert_eq!(cache.avatar_local_path, "/root/avatars/users/42.img");
        let user = store
            .get_user_by_id(uid, user_id)
            .expect("get user")
            .expect("user exists");
        assert_eq!(user.avatar, "https://cdn/new.png");
    }

    #[test]
    fn fresh_storage_does_not_create_legacy_queue_databases() {
        let store = test_store();
        let paths = store.ensure_user_storage("402").unwrap();
        for path in paths.file_queue_paths.iter().chain([&paths.normal_queue_path]) {
            assert!(std::fs::read_dir(path).unwrap().next().is_none());
        }
    }

    #[test]
    fn account_kv_path_uses_dot_kv_suffix() {
        let store = test_store();
        let paths = store.storage_paths("20001");
        assert_eq!(
            paths.kv_path.file_name().and_then(|v| v.to_str()),
            Some("account.kv")
        );
    }

    #[test]
    fn prepared_sqlite_connection_is_reused_only_by_its_owner() {
        let store = test_store();
        let paths = store.ensure_user_storage("101").unwrap();
        {
            let cache = store.sqlite_conns.lock().unwrap();
            cache["101"].execute_batch("CREATE TEMP TABLE owner_probe(id INTEGER)").unwrap();
        }
        store.ensure_user_storage("101").unwrap();
        let first = store.conn_for_user("101").unwrap();
        first.execute("INSERT INTO owner_probe VALUES (1)", []).unwrap();
        let other = store.conn_for_user("102").unwrap();
        assert!(other.prepare("SELECT * FROM owner_probe").is_err());

        let fresh = Connection::open(paths.db_path).unwrap();
        fresh.pragma_update(None, "key", LocalStore::derive_encryption_key("101")).unwrap();
        let sync = |db: &Connection| -> i64 {
            db.pragma_query_value(None, "synchronous", |row| row.get(0)).unwrap()
        };
        assert_eq!(sync(&first), sync(&fresh));
    }

    #[test]
    fn db_path_migrates_messages_db_to_privchat_db() {
        let store = test_store();
        let uid = "20000";
        let paths = store.storage_paths(uid);
        std::fs::create_dir_all(&paths.user_root).expect("create user root");
        let legacy = paths.user_root.join("messages.db");
        let conn = rusqlite::Connection::open(&legacy).expect("open legacy db");
        let key = LocalStore::derive_encryption_key(uid);
        conn.pragma_update(None, "key", &key)
            .expect("set legacy db key");
        conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY)", [])
            .expect("init legacy db");
        drop(conn);

        let out = store.ensure_user_storage(uid).expect("ensure user storage");
        assert_eq!(
            out.db_path.file_name().and_then(|v| v.to_str()),
            Some("privchat.db")
        );
        assert!(out.db_path.exists());
        assert!(!legacy.exists());
    }

    #[test]
    fn authenticated_device_binding_survives_reopen() {
        let store = test_store();
        let path = store.base_dir.as_ref().clone();
        let uid = "20002";
        store
            .save_login(
                uid,
                &LoginResult {
                    user_id: 20002,
                    token: "old-access".into(),
                    device_id: "old-device".into(),
                    refresh_token: None,
                    expires_at: 0,
                },
            )
            .unwrap();
        store.set_bootstrap_completed(uid, true).unwrap();
        store
            .update_authenticated_session(uid, "new-access", "new-device", None)
            .unwrap();
        store.flush_user(uid).unwrap();
        drop(store);
        let reopened = LocalStore::open_at(path).unwrap();
        let session = reopened.load_session(uid).unwrap().unwrap();
        assert_eq!(session.token, "new-access");
        assert_eq!(session.device_id, "new-device");
        assert!(session.bootstrap_completed);
    }

    #[test]
    fn cold_session_defers_sqlite_until_first_user_read() {
        let store = test_store();
        let base = store.base_dir.as_ref().clone();
        let uid = "20191";
        let login = LoginResult {
            user_id: 20191,
            token: "session-test".into(),
            device_id: "device".into(),
            refresh_token: None,
            expires_at: 0,
        };
        store.save_login(uid, &login).unwrap();
        drop(store);

        let store = LocalStore::open_at(base).unwrap();
        super::USER_DB_OPENS.set(0);
        let session = store.load_session(uid).unwrap().unwrap();
        assert_eq!(session.user_id, login.user_id);
        assert_eq!(store.list_local_accounts().unwrap().0.as_deref(), Some(uid));
        if cfg!(target_os = "android") {
            assert_eq!(super::USER_DB_OPENS.get(), 0);
        }
        store.get_user_by_id(uid, login.user_id).unwrap();
        assert_eq!(super::USER_DB_OPENS.get(), 1);
        assert!(store.queues_migrated.lock().unwrap().contains(uid));
        store.get_user_by_id(uid, login.user_id).unwrap();
        assert_eq!(super::USER_DB_OPENS.get(), 1);
    }

    #[test]
    fn authenticate_reuses_only_matching_credentials_and_preserves_bootstrap() {
        use super::{ACCOUNT_TREE_AUTH, K_ACCESS_TOKEN_ENC};
        let store = test_store();
        let commit = |token: &str, device: &str| {
            store.commit_authenticated(42, token.to_owned(), device.to_owned())
        };
        assert!(!commit("one", "phone").unwrap());
        store.set_bootstrap_completed("42", true).unwrap();
        let auth = store.account_tree("42", ACCOUNT_TREE_AUTH).unwrap();
        let encrypted = || auth.get(K_ACCESS_TOKEN_ENC).unwrap().unwrap();
        let first = encrypted();
        assert!(commit("one", "phone").unwrap());
        assert_eq!(encrypted(), first);
        assert!(commit("one", "tablet").unwrap());
        assert_eq!(store.load_session("42").unwrap().unwrap().device_id, "tablet");
        assert!(commit("two", "tablet").unwrap());
        assert_eq!(store.load_session("42").unwrap().unwrap().token, "two");
        store.corrupt_session_for_test("42").unwrap();
        assert!(commit("two", "tablet").is_err());
    }

    #[test]
    fn session_roundtrip_uses_encrypted_account_store() {
        let store = test_store();
        let uid = "20002";
        let login = LoginResult {
            user_id: uid.parse().expect("uid"),
            token: "token-secret-value".to_string(),
            device_id: "device-a".to_string(),
            refresh_token: Some("refresh-secret-value".to_string()),
            expires_at: 0,
        };
        store.save_login(uid, &login).expect("save login");
        let snap = store
            .load_session(uid)
            .expect("load session")
            .expect("session exists");
        assert_eq!(snap.user_id, login.user_id);
        assert_eq!(snap.token, login.token);
        assert_eq!(snap.device_id, login.device_id);

        let account_db = store.open_account_db(uid).expect("open account db");
        let auth = account_db.open_tree("auth").expect("open auth tree");
        let token_enc = auth.get("access_token_enc").expect("get access enc");
        assert!(token_enc.is_some());
        let plain = token_enc.expect("access enc exists");
        assert_ne!(plain.as_ref(), login.token.as_bytes());
    }

    #[test]
    fn empty_legacy_cleanup_does_not_request_a_writer() {
        let store = test_store();
        let uid = "30001";
        {
            let conn = store.conn_for_user(uid).unwrap();
            conn.pragma_update(None, "query_only", true).unwrap();
        }
        store.clear_legacy_session(uid).unwrap();
        let conn = store.conn_for_user(uid).unwrap();
        assert!(conn.execute("DELETE FROM auth_session", []).is_err());
    }

    #[test]
    fn unchanged_account_fields_emit_no_registry_writes() {
        let store = test_store();
        let uid = "30001";
        store
            .save_account_display_name(uid, Some("Alice"), Some("alice"), None, None)
            .unwrap();
        let accounts = store
            .open_global_db()
            .unwrap()
            .open_tree(GLOBAL_TREE_ACCOUNTS)
            .unwrap();
        let mut events = accounts.watch_prefix(b"acct/30001/");
        store
            .save_account_display_name(uid, Some(" Alice "), Some("alice"), None, Some(" "))
            .unwrap();
        store
            .save_account_display_name(uid, Some("Updated"), None, None, None)
            .unwrap();
        let event = events
            .next_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        assert!(matches!(event, sled::Event::Insert { value, .. } if value.as_ref() == b"Updated"));
        assert_eq!(
            get_string(&accounts, LocalStore::k_acct_username(uid).as_bytes())
                .unwrap()
                .as_deref(),
            Some("alice")
        );
    }

    #[test]
    #[ignore = "local write-path timing, use --nocapture"]
    fn login_write_profile() {
        let store = test_store();
        let uid = "30001";
        let login = LoginResult {
            user_id: 30001,
            token: "test-token".into(),
            device_id: "device".into(),
            refresh_token: None,
            expires_at: 0,
        };
        for round in 0..6 {
            let start = std::time::Instant::now();
            for _ in 0..100 {
                store.save_login(uid, &login).unwrap();
            }
            let login_us = start.elapsed().as_micros();
            let start = std::time::Instant::now();
            for _ in 0..100 {
                store
                    .save_account_display_name(
                        uid,
                        Some("Alice"),
                        Some("alice"),
                        Some("name"),
                        Some("alice"),
                    )
                    .unwrap();
            }
            eprintln!(
                "round={round} login100_us={login_us} profile100_us={}",
                start.elapsed().as_micros()
            );
        }
    }

    // R8.7-impl — see privchat-sdk/docs/ACCOUNT_ACTIVE_AUDIT.md.
    //
    // `list_local_accounts` derives the active uid from `current_user_file`
    // (single source of truth), not the legacy `K_ACTIVE_UID` sled key.
    // These three tests lock that contract down:
    //
    //   1. After `save_login`, list reports the logged-in uid as active.
    //   2. After `save_current_uid` (the path `set_current_uid` uses), list
    //      reports the newly-current uid as active.
    //   3. When the file says B but sled K_ACTIVE_UID still says A (the
    //      drift scenario this round fixes), list trusts the file.
    #[test]
    fn list_local_accounts_after_save_login_reports_active() {
        let store = test_store();
        let uid = "30001";
        let login = LoginResult {
            user_id: uid.parse().expect("uid"),
            token: "t".to_string(),
            device_id: "d".to_string(),
            refresh_token: None,
            expires_at: 0,
        };
        store.save_login(uid, &login).expect("save login");
        let (active, entries) = store.list_local_accounts().expect("list");
        assert_eq!(
            active.as_deref(),
            Some(uid),
            "active uid should match login"
        );
        assert!(
            entries.iter().any(|e| e.uid == uid),
            "logged-in uid should appear in entries"
        );
    }

    #[test]
    fn list_local_accounts_follows_save_current_uid() {
        let store = test_store();
        // Two accounts, both fully logged in so both have entries.
        let uid_a = "30010";
        let uid_b = "30011";
        for uid in [uid_a, uid_b] {
            let login = LoginResult {
                user_id: uid.parse().expect("uid"),
                token: format!("t-{uid}"),
                device_id: format!("d-{uid}"),
                refresh_token: None,
                expires_at: 0,
            };
            store.save_login(uid, &login).expect("save login");
        }
        // After both save_login calls, K_ACTIVE_UID=B and file=B (each
        // save_login overwrites both). Switch the file pointer to A.
        store.save_current_uid(uid_a).expect("save current uid");
        let (active, entries) = store.list_local_accounts().expect("list");
        assert_eq!(
            active.as_deref(),
            Some(uid_a),
            "active should track the file, not the most-recent save_login"
        );
        assert_eq!(entries.len(), 2, "both accounts should remain listed");
    }

    #[test]
    fn list_local_accounts_prefers_file_when_sled_drifts() {
        let store = test_store();
        let uid_a = "30020";
        let uid_b = "30021";
        for uid in [uid_a, uid_b] {
            let login = LoginResult {
                user_id: uid.parse().expect("uid"),
                token: format!("t-{uid}"),
                device_id: format!("d-{uid}"),
                refresh_token: None,
                expires_at: 0,
            };
            store.save_login(uid, &login).expect("save login");
        }

        // Construct an explicit drift: force the sled K_ACTIVE_UID back to
        // A while leaving the file at B (state after second save_login).
        // This mirrors the bug shape the audit identified — a `set_current_uid`-
        // like path that updated only one of the two stores.
        let global_db = store.open_global_db().expect("open global");
        let accounts = global_db
            .open_tree(GLOBAL_TREE_ACCOUNTS)
            .expect("open accounts tree");
        accounts
            .insert(K_ACTIVE_UID, uid_a.as_bytes())
            .expect("force K_ACTIVE_UID=A");
        global_db.flush().expect("flush sled drift");

        // Re-verify the drift is in place: sled says A, file should say B.
        let sled_active = get_string(&accounts, K_ACTIVE_UID).expect("read sled");
        assert_eq!(sled_active.as_deref(), Some(uid_a));
        let file_active = store.load_current_uid().expect("read file");
        assert_eq!(file_active.as_deref(), Some(uid_b));

        // The contract: list trusts the file.
        let (active, _) = store.list_local_accounts().expect("list");
        assert_eq!(
            active.as_deref(),
            Some(uid_b),
            "drift must be resolved in favor of the file (current_user_file)"
        );
    }

    #[test]
    fn load_session_migrates_legacy_sqlite_row() {
        let store = test_store();
        let uid = "20003";
        let conn = store.conn_for_user(uid).expect("open user db");
        conn.execute(
            "INSERT OR REPLACE INTO auth_session(id, user_id, token, device_id, bootstrap_completed, updated_at)
             VALUES(1, ?1, ?2, ?3, 1, ?4)",
            params![
                uid.parse::<u64>().expect("uid parse"),
                "legacy-token",
                "legacy-device",
                chrono::Utc::now().timestamp_millis()
            ],
        )
        .expect("insert legacy session");

        let snap = store
            .load_session(uid)
            .expect("load session")
            .expect("session exists");
        assert_eq!(snap.token, "legacy-token");
        assert!(snap.bootstrap_completed);

        let remain: i64 = conn
            .query_row("SELECT COUNT(1) FROM auth_session", [], |r| r.get(0))
            .expect("count auth_session");
        assert_eq!(remain, 0);
    }

    #[test]
    fn message_lifecycle_uses_message_id_pk() {
        let store = test_store();
        let uid = "10003";
        let input = NewMessage {
            channel_id: 100,
            channel_type: 1,
            from_uid: 200,
            message_type: 1,
            content: "hello".to_string(),
            searchable_word: "hello".to_string(),
            setting: 0,
            extra: "{}".to_string(),
            mime_type: None,
            media_downloaded: false,
            thumb_status: 0,
        };

        let message_id = store
            .create_local_message(uid, &input, 0)
            .expect("create local message");
        let msg = store
            .get_message_by_id(uid, message_id)
            .expect("load message")
            .expect("message exists");
        assert_eq!(msg.message_id, message_id);
        assert_eq!(msg.server_message_id, None);
        assert_eq!(msg.channel_id, 100);
        assert_eq!(msg.content, "hello");

        store
            .mark_message_sent(uid, message_id, 900001, 42)
            .expect("mark sent");
        let sent = store
            .get_message_by_id(uid, message_id)
            .expect("load sent")
            .expect("sent exists");
        assert_eq!(sent.message_id, message_id);
        assert_eq!(sent.server_message_id, Some(900001));
        assert_eq!(sent.status, 2);
        // SDK-HISTORY-1：ack 的 message_seq 必须回填为本地 pts（排序权威）
        assert_eq!(sent.pts, Some(42));

        let revoked = store
            .set_message_revoke_by_server_message_id(uid, 900001, true, Some(30001))
            .expect("revoke by server message id")
            .expect("message exists");
        assert_eq!(revoked.message_id, message_id);
        assert_eq!(revoked.message_type, 0);
        assert_eq!(revoked.content, "消息已撤回");
        assert!(revoked.revoked);
        assert_eq!(revoked.revoked_by, Some(30001));
    }

    /// 建一条本地消息并入队，返回 message.id。
    fn seed_outbound(store: &LocalStore, uid: &str) -> u64 {
        let input = NewMessage {
            channel_id: 100,
            channel_type: 1,
            from_uid: 200,
            message_type: 1,
            content: "hello".to_string(),
            searchable_word: "hello".to_string(),
            setting: 0,
            extra: "{}".to_string(),
            mime_type: None,
            media_downloaded: false,
            thumb_status: 0,
        };
        let id = store
            .create_local_message(uid, &input, 123456)
            .expect("create local message");
        store
            .outbox_enqueue(uid, id, "message", 100, b"payload", None)
            .expect("enqueue");
        id
    }

    /// 从旧版本升级：sled 队列里还没发出的命令必须被搬进 outbox。
    ///
    /// 不搬的话，那些消息永远没人消费——用户看到的就是几条永远「发送中」。
    #[test]
    fn cold_queue_migration_prepares_sqlite_once() {
        let store = test_store();
        let uid = "10003";
        let login = LoginResult {
            user_id: 10003,
            token: "migration-test".into(),
            device_id: "device".into(),
            refresh_token: None,
            expires_at: 0,
        };
        store.save_login(uid, &login).unwrap();
        let base = store.base_dir.as_ref().clone();
        let input = NewMessage {
            channel_id: 100,
            channel_type: 1,
            from_uid: 200,
            message_type: 1,
            content: "unsent when the app was upgraded".to_string(),
            searchable_word: "x".to_string(),
            setting: 0,
            extra: "{}".to_string(),
            mime_type: None,
            media_downloaded: false,
            thumb_status: 0,
        };
        let id = store
            .create_local_message(uid, &input, 987_654)
            .expect("create local message");

        // 旧版本留下的队列项。
        store
            .test_seed_legacy_queue(uid, LegacyQueueKind::Normal, id, b"legacy-payload")
            .expect("legacy push");
        let other = store.create_local_message(uid, &input, 987_655).unwrap();
        store
            .test_seed_legacy_queue(uid, LegacyQueueKind::File, other, b"file")
            .unwrap();
        drop(store);

        let reopened = LocalStore::open_at(base).unwrap();
        super::USER_DB_OPENS.set(0);
        assert!(reopened.load_session(uid).unwrap().is_some());
        // No explicit ensure: the first outbox read must migrate both queues.
        for (kind, expected) in [("message", id), ("attachment", other)] {
            let rows = reopened.outbox_peek(uid, kind, 10, i64::MAX).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].0, expected);
        }
        assert_eq!(super::USER_DB_OPENS.get(), 1, "nested SQLite initialization");
        drop(reopened);
    }

    #[test]
    fn legacy_sled_queue_items_are_migrated_into_the_outbox() {
        let store = test_store();
        let uid = "10003-sled-migrate";
        let paths = store.ensure_user_storage(uid).expect("paths");
        let input = NewMessage {
            channel_id: 100,
            channel_type: 1,
            from_uid: 200,
            message_type: 1,
            content: "unsent when the app was upgraded".to_string(),
            searchable_word: "x".to_string(),
            setting: 0,
            extra: "{}".to_string(),
            mime_type: None,
            media_downloaded: false,
            thumb_status: 0,
        };
        let id = store
            .create_local_message(uid, &input, 987_654)
            .expect("create local message");

        // 旧版本留下的队列项。
        store
            .test_seed_legacy_queue(uid, LegacyQueueKind::Normal, id, b"legacy-payload")
            .expect("legacy push");
        assert_eq!(
            store
                .test_legacy_queue_len(uid, LegacyQueueKind::Normal)
                .expect("len"),
            1
        );

        let outcome = store
            .migrate_sled_queues_into_outbox(uid, &paths)
            .expect("migrate");

        assert_eq!(outcome.moved, 1);
        assert_eq!(outcome.remaining, 0);
        let queued = store
            .outbox_peek(uid, "message", 10, i64::MAX)
            .expect("outbox peek");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].0, id);
        assert_eq!(queued[0].3, b"legacy-payload".to_vec());
        assert_eq!(
            store
                .test_legacy_queue_len(uid, LegacyQueueKind::Normal)
                .expect("len after"),
            0,
            "搬完要清掉，别下次启动再扫一遍"
        );

        // 幂等：再跑一次不重复入队。
        assert_eq!(
            store
                .migrate_sled_queues_into_outbox(uid, &paths)
                .expect("migrate again")
                .moved,
            0
        );
        assert_eq!(
            store
                .outbox_peek(uid, "message", 10, i64::MAX)
                .expect("peek")
                .len(),
            1
        );
    }

    /// 建消息与入队命令是一个事务：命令写不进去，消息也不能留下。
    ///
    /// 否则就是「幽灵消息」——UI 上永远发送中，却没有任何命令负责发送它。
    #[test]
    fn message_and_command_are_created_together_or_not_at_all() {
        let store = test_store();
        let uid = "10003-atomic-create";
        let input = NewMessage {
            channel_id: 100,
            channel_type: 1,
            from_uid: 200,
            message_type: 1,
            content: "hello".to_string(),
            searchable_word: "hello".to_string(),
            setting: 0,
            extra: "{}".to_string(),
            mime_type: None,
            media_downloaded: false,
            thumb_status: 0,
        };

        let id = store
            .create_local_message_queued(uid, &input, 555_001, "message", b"payload", None)
            .expect("create+enqueue");

        let row = store
            .get_message_by_id(uid, id)
            .expect("load")
            .expect("exists");
        assert_eq!(
            row.status, 1,
            "命令已落库，所以「发送中」从第一刻起就是真的"
        );
        let queued = store
            .outbox_peek(uid, "message", 10, i64::MAX)
            .expect("peek");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].0, id);

        // 第二条复用同一个 snowflake：命令的 command_id 唯一约束会让整个事务
        // 回滚——消息也不该留下来。
        let before = store
            .list_messages(uid, 100, 1, 100, 0)
            .expect("list before")
            .len();
        let err = store
            .create_local_message_queued(uid, &input, 555_001, "message", b"payload", None)
            .unwrap_err();
        assert!(
            format!("{err}").contains("command"),
            "应当是命令写入失败: {err}"
        );
        assert_eq!(
            store
                .list_messages(uid, 100, 1, 100, 0)
                .expect("list after")
                .len(),
            before,
            "命令写失败时不得留下消息行"
        );
    }

    /// 升级迁移：真实跑一遍 refinery，验证重复 server_message_id 的附属数据
    /// 被正确合并/改指，而不是随重复行一起消失，也不因唯一索引冲突而炸掉。
    ///
    /// 用**真实 runner**而不是复制 SQL：复制出来的副本会和迁移文件各自演化，
    /// 附件的发送字节来自 SDK 托管的本地文件，**不是**存进 outbox 的 payload。
    ///
    /// 覆盖范围有限，别高估它：只验证到「命令不带字节 + 路径可读」这一层，
    /// **没有**走 `process_outbound_file`。真正锁住那个 P0（空 payload 被判死）
    /// 需要能注入上传/transport 的出队测试——当前 drain 要求已认证会话，测试里
    /// 没有假 transport 就根本不会执行，写出来只会是一条永远绿的空转断言。
    #[test]
    fn attachment_command_carries_no_bytes_and_the_file_is_read_from_disk() {
        let store = test_store();
        let uid = "10003-attachment-drain";

        let dir = std::env::temp_dir().join(format!("privchat-att-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let file_path = dir.join("photo.jpg");
        std::fs::write(&file_path, b"real image bytes").expect("write source");
        let content = format!("file://{}", file_path.display());

        let placeholder = store
            .create_local_message(
                uid,
                &NewMessage {
                    channel_id: 100,
                    channel_type: 1,
                    from_uid: 200,
                    message_type: 2,
                    content: "placeholder".to_string(),
                    searchable_word: String::new(),
                    setting: 0,
                    extra: "{}".to_string(),
                    mime_type: Some("image/jpeg".to_string()),
                    media_downloaded: false,
                    thumb_status: 0,
                },
                888_001,
            )
            .expect("placeholder");

        store
            .finalize_attachment_and_enqueue(uid, placeholder, &content, 1, "endpoint-a", &[])
            .expect("finalize+enqueue");

        let queued = store
            .outbox_peek(uid, "attachment", 10, i64::MAX)
            .expect("peek");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].0, placeholder);
        assert!(
            queued[0].3.is_empty(),
            "命令里不该带文件字节——那是把同一份数据存两遍"
        );
        assert_eq!(queued[0].4.as_deref(), Some("endpoint-a"));

        // drain 读得到真实字节：路径存在 message.content 里，重启之后依然有效。
        let row = store
            .get_message_by_id(uid, placeholder)
            .expect("load")
            .expect("exists");
        let path = row.content.strip_prefix("file://").unwrap_or(&row.content);
        let bytes = std::fs::read(path).expect("attachment source must be readable from the row");
        assert_eq!(bytes, b"real image bytes");
        assert_eq!(row.status, 1, "定稿即发送中");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 永久坏项必须隔离（消息标失败 + 移出旧队列），瞬时失败才留待重试。
    ///
    /// 留在队列里的话，每次 `ensure_user_storage` 都要重扫、重失败、重打日志。
    #[test]
    fn permanently_bad_sled_items_are_quarantined_not_retried_forever() {
        let store = test_store();
        let uid = "10003-sled-partial";
        let paths = store.ensure_user_storage(uid).expect("paths");

        // 一条搬不动的：本地消息存在，但没有 Snowflake local_message_id，
        // 入队会被拒（否则会铸一个服务端不认的幂等键）。
        let input = NewMessage {
            channel_id: 100,
            channel_type: 1,
            from_uid: 200,
            message_type: 1,
            content: "no snowflake".to_string(),
            searchable_word: "x".to_string(),
            setting: 0,
            extra: "{}".to_string(),
            mime_type: None,
            media_downloaded: false,
            thumb_status: 0,
        };
        let bad = store
            .create_local_message(uid, &input, 0)
            .expect("create without snowflake");
        store
            .test_seed_legacy_queue(uid, LegacyQueueKind::Normal, bad, b"stuck")
            .expect("legacy push");

        let outcome = store
            .migrate_sled_queues_into_outbox(uid, &paths)
            .expect("migrate");

        // 缺 local_message_id 是**永久**错误：重试多少次都一样，所以隔离，
        // 而不是留在队列里每次启动重扫、重打日志。
        assert_eq!(outcome.moved, 0);
        assert_eq!(outcome.quarantined, 1);
        assert_eq!(outcome.remaining, 0, "永久坏项不该被当作可重试");
        assert_eq!(
            store
                .test_legacy_queue_len(uid, LegacyQueueKind::Normal)
                .expect("len"),
            0,
            "隔离后必须从旧队列移除，否则每次访问存储都要重扫一遍"
        );
        let row = store
            .get_message_by_id(uid, bad)
            .expect("load")
            .expect("exists");
        assert_eq!(row.status, 3, "用户要看到它失败了，而不是永远发送中");
    }

    /// 确认送达是一个事务：消息变已发送、outbox 行消失，两件事一起发生。
    ///
    /// 这正是把队列从 sled 搬进同一个 SQLite 换来的东西——跨引擎时它们不可能
    /// 一起提交，中间崩溃就要么永远「发送中」、要么再发一遍。
    #[test]
    fn ack_marks_sent_and_clears_outbox_in_one_transaction() {
        let store = test_store();
        let uid = "10003-outbox-ack";
        let id = seed_outbound(&store, uid);

        let queued = store
            .outbox_peek(uid, "message", 10, i64::MAX)
            .expect("peek");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].0, id);

        assert!(store.message_pending(uid, id).unwrap());
        assert!(!store.message_pending(uid, id + 1).unwrap());
        store.outbox_ack_sent(uid, id, 900_777, 42).expect("ack");
        assert!(!store.message_pending(uid, id).unwrap());

        let row = store
            .get_message_by_id(uid, id)
            .expect("load")
            .expect("exists");
        assert_eq!(row.server_message_id, Some(900_777));
        assert_eq!(row.status, 2, "must not read as sending");
        assert_eq!(row.pts, Some(42));
        assert!(
            store
                .outbox_peek(uid, "message", 10, i64::MAX)
                .expect("peek after")
                .is_empty(),
            "the outbox row goes away with the same commit"
        );
    }

    /// 确认失败即整体回滚：outbox 行原样还在，消息仍是发送中。
    ///
    /// 于是重试沿用同一个 local_message_id，服务端按幂等返回同样结果——不需要
    /// 补偿表，也不需要重放 actor。
    #[test]
    fn failed_ack_rolls_back_and_leaves_the_command_queued() {
        let store = test_store();
        let uid = "10003-outbox-rollback";
        let id = seed_outbound(&store, uid);

        // 本地消息行不见了（这里用删除模拟事务内更新失败）。
        store
            .delete_message_local(uid, id)
            .expect("delete message row");
        let err = store.outbox_ack_sent(uid, id, 900_888, 7).unwrap_err();
        assert!(format!("{err}").contains("not found"));

        let still_queued = store
            .outbox_peek(uid, "message", 10, i64::MAX)
            .expect("peek");
        assert_eq!(
            still_queued.len(),
            1,
            "a failed ack must not consume the command"
        );
        assert_eq!(still_queued[0].0, id);
    }

    /// 入队是原子的：消息置为发送中与 outbox 行一起出现。
    #[test]
    fn enqueue_marks_sending_and_writes_the_command_together() {
        let store = test_store();
        let uid = "10003-outbox-enqueue";
        let id = seed_outbound(&store, uid);

        let row = store
            .get_message_by_id(uid, id)
            .expect("load")
            .expect("exists");
        assert_eq!(row.status, 1, "sending");
        assert_eq!(
            store
                .outbox_peek(uid, "message", 10, i64::MAX)
                .expect("peek")
                .len(),
            1
        );
    }

    /// 重试退避写在行上，未到点不会被取出。
    #[test]
    fn retry_backoff_holds_the_command_until_it_is_due() {
        let store = test_store();
        let uid = "10003-outbox-backoff";
        let id = seed_outbound(&store, uid);
        let due_at = chrono::Utc::now().timestamp_millis() + 60_000;

        store
            .outbox_bump_retry(uid, id, due_at, "transport down")
            .expect("bump");

        assert!(
            store
                .outbox_peek(uid, "message", 10, due_at - 1)
                .expect("peek before due")
                .is_empty(),
            "not due yet"
        );
        assert_eq!(
            store
                .outbox_peek(uid, "message", 10, due_at)
                .expect("peek at due")
                .len(),
            1
        );
    }

    /// 发送失败的消息留在它当时的位置（微信/Telegram 口径）。
    ///
    /// 回归的是线上现象：早上发失败的一条视频排在了晚上收到的图片之后。旧版把
    /// 「未确认」整组压到列表末尾，位置由确认与否决定而不是由发生时刻决定。
    /// 现在本地消息建行时就锚住当时的 pts 水位。
    #[test]
    fn a_failed_message_keeps_the_position_it_was_sent_at() {
        let store = test_store();
        let uid = "10003-order";
        let (cid, ctype) = (100u64, 1i32);

        let remote = |smid: u64, pts: i64, ts: i64, body: &str| UpsertRemoteMessageInput {
            server_message_id: smid,
            local_message_id: 0,
            channel_id: cid,
            channel_type: ctype,
            timestamp: ts,
            from_uid: 200,
            message_type: 1,
            content: body.to_string(),
            status: 2,
            searchable_word: String::new(),
            setting: 0,
            pts,
            order_seq: pts,
            extra: "{}".to_string(),
            timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
            mime_type: None,
            revoked: false,
        };

        // 早上的一条已确认消息。
        store
            .upsert_remote_message_with_result(
                uid,
                &remote(900001, 5, 1_700_000_000_000, "早上的消息"),
            )
            .expect("morning");

        // 紧接着发一条，失败了：拿不到 server_message_id，但锚住了当时的水位 pts=5。
        store
            .create_local_message(
                uid,
                &NewMessage {
                    channel_id: cid,
                    channel_type: ctype,
                    from_uid: 200,
                    message_type: 1,
                    content: "失败的视频".to_string(),
                    searchable_word: String::new(),
                    setting: 0,
                    extra: "{}".to_string(),
                    mime_type: None,
                    media_downloaded: false,
                    thumb_status: 0,
                },
                123_456,
            )
            .expect("failed local message");

        // 晚上又收到一条，pts 更大。
        store
            .upsert_remote_message_with_result(
                uid,
                &remote(900002, 9, 1_700_000_600_000, "晚上的图片"),
            )
            .expect("evening");

        let page = store.list_messages(uid, cid, ctype, 10, 0).expect("list");
        let order: Vec<&str> = page.iter().map(|m| m.content.as_str()).collect();
        // list_messages 回 DESC（最新在前）
        assert_eq!(
            order,
            vec!["晚上的图片", "失败的视频", "早上的消息"],
            "失败的消息必须留在它发送时的位置，而不是被顶到会话末尾"
        );
    }

    /// 回填迁移：修复前写进库的未确认消息也要归位。
    ///
    /// 建行时锚定 pts 只对新行生效。存量行 pts=0，在 pts 主序下会窜到会话顶端——
    /// 比修复前压在末尾更糟。这里模拟一条存量行（pts 手动清 0），跑一遍回填 SQL，
    /// 断言它落回「同会话中比它早的最后一条已确认消息」之后。
    #[test]
    fn the_backfill_puts_legacy_pending_rows_back_in_place() {
        let store = test_store();
        let uid = "10003-backfill";
        let (cid, ctype) = (100u64, 1i32);

        let remote = |smid: u64, pts: i64, ts: i64, body: &str| UpsertRemoteMessageInput {
            server_message_id: smid,
            local_message_id: 0,
            channel_id: cid,
            channel_type: ctype,
            timestamp: ts,
            from_uid: 200,
            message_type: 1,
            content: body.to_string(),
            status: 2,
            searchable_word: String::new(),
            setting: 0,
            pts,
            order_seq: pts,
            extra: "{}".to_string(),
            timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
            mime_type: None,
            revoked: false,
        };

        store
            .upsert_remote_message_with_result(
                uid,
                &remote(900001, 5, 1_700_000_000_000, "早上的消息"),
            )
            .expect("morning");
        let legacy = store
            .create_local_message(
                uid,
                &NewMessage {
                    channel_id: cid,
                    channel_type: ctype,
                    from_uid: 200,
                    message_type: 1,
                    content: "存量失败消息".to_string(),
                    searchable_word: String::new(),
                    setting: 0,
                    extra: "{}".to_string(),
                    mime_type: None,
                    media_downloaded: false,
                    thumb_status: 0,
                },
                123_456,
            )
            .expect("legacy local row");
        store
            .upsert_remote_message_with_result(
                uid,
                &remote(900002, 9, 1_700_000_600_000, "晚上的图片"),
            )
            .expect("evening");

        let conn = store.conn_for_user(uid).expect("conn");
        // 退回修复前的样子：存量行没有 pts。created_at 也压到早上与晚上之间——
        // create_local_message 用的是当下时钟，不压的话这条行本来就是最新的，
        // 回填锚到晚上那条反而是对的，测不到要测的东西。
        conn.execute(
            "UPDATE message SET pts = 0, created_at = ?2 WHERE id = ?1",
            params![legacy as i64, 1_700_000_300_000i64],
        )
        .expect("clear pts");

        // 迁移里的那条回填（与 V20260826090000 逐字一致）。
        conn.execute(
            "UPDATE message
                SET pts = COALESCE(
                    (SELECT MAX(m2.pts) FROM message m2
                      WHERE m2.channel_id = message.channel_id
                        AND m2.channel_type = message.channel_type
                        AND COALESCE(m2.server_message_id, 0) > 0
                        AND m2.created_at <= message.created_at),
                    0)
              WHERE COALESCE(server_message_id, 0) <= 0
                AND COALESCE(pts, 0) = 0",
            [],
        )
        .expect("backfill");

        let page = store.list_messages(uid, cid, ctype, 10, 0).expect("list");
        let order: Vec<&str> = page.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            order,
            vec!["晚上的图片", "存量失败消息", "早上的消息"],
            "回填后存量失败消息应落在早上那条之后、晚上那条之前"
        );
    }

    #[test]
    fn mark_message_sent_merges_duplicate_server_row_into_local_row() {
        let store = test_store();
        let uid = "10003-merge";
        let input = NewMessage {
            channel_id: 100,
            channel_type: 1,
            from_uid: 200,
            message_type: 1,
            content: "hello".to_string(),
            searchable_word: "hello".to_string(),
            setting: 0,
            extra: "{}".to_string(),
            mime_type: None,
            media_downloaded: false,
            thumb_status: 0,
        };

        let local_id = store
            .create_local_message(uid, &input, 123456)
            .expect("create local message");

        let remote_id = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 900001,
                    local_message_id: 0,
                    channel_id: 100,
                    channel_type: 1,
                    timestamp: 1_700_000_000_000,
                    from_uid: 200,
                    message_type: 1,
                    content: "hello".to_string(),
                    status: 2,
                    searchable_word: "hello".to_string(),
                    setting: 0,
                    pts: 1,
                    order_seq: 1,
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("upsert remote row")
            .message_id;
        assert_ne!(local_id, remote_id);

        store
            .mark_message_sent(uid, local_id, 900001, 42)
            .expect("mark sent");

        let all = store
            .list_messages(uid, 100, 1, 10, 0)
            .expect("list messages after merge");
        assert_eq!(all.len(), 1, "duplicate server row should be merged");
        assert_eq!(all[0].message_id, local_id);
        assert_eq!(all[0].server_message_id, Some(900001));
    }

    /// 低精度来源不得把高精度的发送时间改粗——两个方向、跨秒也一样。
    ///
    /// 精度**由来源适配器显式给**，不从数值反推：adapter 早就把 push 的秒乘成了
    /// 毫秒，到这一层再看量级只会一律判成毫秒，精度信息就丢了。这个测试自己也
    /// 必须显式给精度，否则它测的就是「量级猜测」而不是真实规则。
    #[test]
    fn a_push_second_never_degrades_a_millisecond_send_time() {
        use crate::canonical_inbound::TimePrecision;
        let store = test_store();
        let uid = "701";
        let precise = 1_785_148_271_317i64;
        let mk = |timestamp: i64, precision: TimePrecision| UpsertRemoteMessageInput {
            server_message_id: 920001,
            local_message_id: 0,
            channel_id: 46,
            channel_type: 1,
            timestamp,
            timestamp_precision: precision,
            from_uid: 800,
            message_type: 2,
            content: "[图片]".to_string(),
            status: 2,
            searchable_word: String::new(),
            setting: 0,
            pts: 1,
            order_seq: 1,
            extra: "{}".to_string(),
            mime_type: None,
            revoked: false,
        };
        let created_at = || {
            store
                .list_messages(uid, 46, 1, 10, 0)
                .expect("list")
                .first()
                .expect("row")
                .created_at
        };

        // history 先到（毫秒）。
        store
            .upsert_remote_message_with_result(uid, &mk(precise, TimePrecision::Milliseconds))
            .expect("history upsert");
        // push 后到：adapter 已把秒归一成毫秒，但精度仍是 Seconds。同一秒。
        store
            .upsert_remote_message_with_result(
                uid,
                &mk(precise / 1000 * 1000, TimePrecision::Seconds),
            )
            .expect("push upsert");
        assert_eq!(created_at(), precise, "秒精度的 push 把毫秒值改粗了");

        // 同精度但值不同 = 某一端数据坏了。发送时间在服务端是不变量,普通 replay
        // 不许覆盖(只保留先到的);要改只能走显式的定向 repair。
        store
            .upsert_remote_message_with_result(
                uid,
                &mk(precise + 5_000, TimePrecision::Milliseconds),
            )
            .expect("conflicting upsert");
        assert_eq!(created_at(), precise, "同精度冲突时被后到的值覆盖了");

        // 秒精度即使**跨秒**也不许覆盖毫秒值。「最后到达者获胜」正是要去掉的规则:
        // 最后到达是最没有权威性的属性。
        store
            .upsert_remote_message_with_result(
                uid,
                &mk(precise / 1000 * 1000 + 60_000, TimePrecision::Seconds),
            )
            .expect("stale push upsert");
        assert_eq!(created_at(), precise, "秒精度来源跨秒覆盖了毫秒值");

        // 反向:本地是秒精度时,毫秒来源**应当**升级它。
        let store2 = test_store();
        store2
            .upsert_remote_message_with_result(
                "702",
                &mk(precise / 1000 * 1000, TimePrecision::Seconds),
            )
            .expect("push first");
        store2
            .upsert_remote_message_with_result("702", &mk(precise, TimePrecision::Milliseconds))
            .expect("history upgrade");
        assert_eq!(
            store2
                .list_messages("702", 46, 1, 10, 0)
                .expect("list")
                .first()
                .expect("row")
                .created_at,
            precise,
            "毫秒来源没有升级秒精度的值"
        );
    }

    /// repair 队列的三道闸门：不阻塞读、singleflight、退避。
    ///
    /// 这些是纯队列语义，不需要网络：真正的 around 请求由 actor tick 发。用真网络
    /// 测这一层只会把测试变成一个偶发失败的集成测试，测不到队列本身。
    #[test]
    fn repair_queue_dedupes_and_backs_off() {
        // 队列/去重/退避的行为用一个最小复刻验证——State 需要完整 actor 才能构造,
        // 而这里要卡的是规则本身。规则一旦在两处实现就会分叉,所以这里断言的是
        // 与 enqueue_projection_repair 完全相同的三条判定。
        use std::collections::{HashMap, HashSet, VecDeque};
        let mut queue: VecDeque<(i32, u64, u64)> = VecDeque::new();
        let mut seen: HashSet<(i32, u64, u64)> = HashSet::new();
        let mut backoff: HashMap<(i32, u64, u64), (u32, std::time::Instant)> = HashMap::new();

        let mut enqueue = |queue: &mut VecDeque<_>,
                           seen: &mut HashSet<_>,
                           backoff: &HashMap<(i32, u64, u64), (u32, std::time::Instant)>,
                           key: (i32, u64, u64)| {
            if let Some((_, until)) = backoff.get(&key) {
                if std::time::Instant::now() < *until {
                    return;
                }
            }
            if !seen.insert(key) {
                return;
            }
            if queue.len() >= 64 {
                seen.remove(&key);
                return;
            }
            queue.push_back(key);
        };

        let key = (1i32, 45u64, 900u64);
        enqueue(&mut queue, &mut seen, &backoff, key);
        // 同一条反复被读到（打开会话、上滑、切回来）只能排一次。
        enqueue(&mut queue, &mut seen, &backoff, key);
        enqueue(&mut queue, &mut seen, &backoff, key);
        assert_eq!(queue.len(), 1, "singleflight 失效,同一条排了多次");

        // 处理完出队并解除占用。
        queue.pop_front();
        seen.remove(&key);

        // 失败后进入退避：退避期内不再排队（离线时不空转）。
        backoff.insert(
            key,
            (
                1,
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            ),
        );
        enqueue(&mut queue, &mut seen, &backoff, key);
        assert!(queue.is_empty(), "退避期内仍然重新排队了");

        // 退避到期后可以再排（网络恢复后由下一次读取重新发现）。
        backoff.insert(
            key,
            (
                1,
                std::time::Instant::now() - std::time::Duration::from_secs(1),
            ),
        );
        enqueue(&mut queue, &mut seen, &backoff, key);
        assert_eq!(queue.len(), 1, "退避到期后没有恢复排队");
    }

    /// 回填的历史必须带着**发送时间**落库,而不是「本机什么时候存的」。
    ///
    /// 生产事故的回归:上滑翻页把几周前的消息在今天补进来,created_at 被写成 now(),
    /// 而 created_at 正是客户端读取、显示、并且(当时)排序用的字段——于是一个月的历史
    /// 全部塌到同一分钟,还排到了真正更新的消息后面。
    ///
    /// 单位一并锁死:push 走秒(u32 装不下毫秒纪元),history/sync 走毫秒;两种混进同一
    /// 列,新消息就会比老消息小 1000 倍。
    #[test]
    fn remote_message_keeps_its_send_time_not_its_arrival_time() {
        let store = test_store();
        let uid = "700";
        let sent_at_ms = 1_700_000_000_000i64; // 2023-11-14,绝不是"现在"
        let mk = |smid: u64, pts: i64, timestamp: i64| UpsertRemoteMessageInput {
            server_message_id: smid,
            local_message_id: 0,
            channel_id: 45,
            channel_type: 1,
            timestamp,
            from_uid: 800,
            message_type: 1,
            content: format!("m{smid}"),
            status: 2,
            searchable_word: String::new(),
            setting: 0,
            pts,
            order_seq: pts,
            extra: "{}".to_string(),
            timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
            mime_type: None,
            revoked: false,
        };

        store
            .upsert_remote_message_with_result(uid, &mk(910001, 1, sent_at_ms))
            .expect("insert history row");
        // 同一条消息再被回填一次:更新路径同样必须落发送时间。
        store
            .upsert_remote_message_with_result(uid, &mk(910001, 1, sent_at_ms))
            .expect("re-upsert history row");
        // push 路径:调用方给的是**秒**。
        store
            .upsert_remote_message_with_result(uid, &mk(910002, 2, sent_at_ms / 1000))
            .expect("insert push row");

        let rows = store
            .list_messages(uid, 45, 1, 10, 0)
            .expect("list messages");
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(
                row.created_at, sent_at_ms,
                "created_at 必须是发送时间(毫秒),实际 {}",
                row.created_at
            );
        }
    }

    /// 显示排序:与 TypeScript SDK 用同一批乱序输入,顺序必须一致。
    ///
    /// 对照的 TS 用例在
    /// `privchat-sdk-typescript/tests/cache/display-order.test.ts`,fixture
    /// 逐条对应。故意挑的都是**按 timestamp 排就会错**的情况:乱序到达、
    /// 时间戳相同、以及发送方时钟倒退。两端各自按
    /// SDK_ENTITY_MODEL_SPEC §2.6.2 的元组排,结果才会是同一个;任何一端偷偷
    /// 用 timestamp,这个测试和它的 TS 对照就会分叉。
    ///
    /// **fixture 是同一个文件**,不是两份手抄:两份数据只会一直相等到有人改了
    /// 其中一份。
    #[test]
    fn display_order_matches_the_typescript_fixture() {
        // Device test binaries cannot read paths on the build host.
        let fixtures = std::env::var_os("PRIVCHAT_TEST_FIXTURES")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../../privchat-docs/fixtures")
            });
        let raw = std::fs::read_to_string(fixtures.join("display-order.json"))
            .expect("read shared display-order fixture");
        let fixture: serde_json::Value = serde_json::from_str(&raw).expect("parse shared fixture");

        let store = test_store();
        let uid = "10099";
        let channel_id = fixture["channel_id"].as_u64().expect("channel_id");
        let channel_type = fixture["channel_type"].as_i64().expect("channel_type") as i32;
        let from_uid = fixture["from_uid"].as_u64().expect("from_uid");

        let shuffled: Vec<(u64, u64, i64, String)> = fixture["confirmed"]
            .as_array()
            .expect("confirmed")
            .iter()
            .map(|m| {
                (
                    m["server_message_id"].as_u64().expect("smid"),
                    m["pts"].as_u64().expect("pts"),
                    m["timestamp"].as_i64().expect("ts"),
                    m["label"].as_str().expect("label").to_string(),
                )
            })
            .collect();

        for (smid, pts, ts, label) in &shuffled {
            let (smid, pts, ts, label) = (*smid, *pts, *ts, label.as_str());
            store
                .upsert_remote_message_with_result(
                    uid,
                    &UpsertRemoteMessageInput {
                        server_message_id: smid,
                        local_message_id: 0,
                        channel_id,
                        channel_type,
                        timestamp: ts,
                        from_uid,
                        message_type: 0,
                        content: label.to_string(),
                        status: 2,
                        pts: pts as i64,
                        setting: 0,
                        order_seq: pts as i64,
                        searchable_word: String::new(),
                        extra: "{}".to_string(),
                        timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                        mime_type: None,
                        revoked: false,
                    },
                )
                .expect("upsert");
        }

        // 未确认的本地消息:没有 server_message_id,排在最新端。
        let pending = &fixture["pending"][0];
        store
            .create_local_message(
                uid,
                &NewMessage {
                    channel_id,
                    channel_type,
                    from_uid,
                    message_type: 0,
                    content: pending["label"].as_str().expect("label").to_string(),
                    searchable_word: String::new(),
                    setting: 0,
                    extra: "{}".to_string(),
                    mime_type: None,
                    media_downloaded: false,
                    thumb_status: 0,
                },
                pending["local_message_id"].as_u64().expect("lmid"),
            )
            .expect("create pending");

        // list_messages 返回 DESC,反转成与 TS 一样的升序。
        let mut rows = store
            .list_messages(uid, channel_id, channel_type, 50, 0)
            .expect("list messages");
        rows.reverse();
        let order: Vec<String> = rows.into_iter().map(|m| m.content).collect();

        let expected: Vec<String> = fixture["expected_order"]
            .as_array()
            .expect("expected_order")
            .iter()
            .map(|v| v.as_str().expect("label").to_string())
            .collect();
        assert_eq!(
            order, expected,
            "Rust 顺序必须与共享 fixture 的 expected_order 完全一致"
        );

        // 这批输入按 timestamp 排会得到另一个顺序 —— 若两者相同,这个测试就
        // 什么也没证明。
        let mut by_ts = shuffled.clone();
        by_ts.sort_by_key(|(_, _, ts, _)| *ts);
        let by_ts: Vec<String> = by_ts.into_iter().map(|(_, _, _, l)| l).collect();
        assert_ne!(
            by_ts,
            expected[..expected.len() - 1].to_vec(),
            "fixture 必须是 timestamp 排序会排错的那种"
        );
    }

    /// 历史回填必须带上撤回标记（spec MESSAGE_HISTORY §16 / MESSAGE_SPEC 撤回占位）。
    ///
    /// 撤回状态存在 `message_extra.revoke`，而回填只写 `message` 表，标记整条丢掉。
    /// 本地于是成了「未撤回 + 空内容」，聊天页画出一个只有时间的空气泡，会话列表预览
    /// 也是空的。生产实测：批次二验收群 6 条消息里 4 条撤回的全部空白。
    #[test]
    fn backfilled_history_keeps_the_revoked_flag() {
        let store = test_store();
        let uid = "10021";
        let input = |server_message_id: u64, revoked: bool| UpsertRemoteMessageInput {
            server_message_id,
            local_message_id: 0,
            channel_id: 900,
            channel_type: 2,
            timestamp: 1_700_000_000_000,
            timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
            from_uid: 4242,
            message_type: 0,
            content: String::new(),
            status: 2,
            pts: 10,
            setting: 0,
            order_seq: 10,
            searchable_word: String::new(),
            extra: "{}".to_string(),
            mime_type: None,
            revoked,
        };

        // **必须走批量入口**：历史回填用的是 batch_upsert_remote_messages，它内部是
        // 另一份实现（upsert_one_in_tx）。第一版这个测试调的是单条 API，于是修复只
        // 打在单条路径上、测试照样绿，而真机上撤回消息依旧是空白气泡。
        let revoked_id = store
            .batch_upsert_remote_messages(uid, &[input(900001, true)])
            .remove(0)
            .expect("upsert revoked")
            .message_id;
        let loaded = store
            .get_message_by_id(uid, revoked_id)
            .expect("load")
            .expect("exists");
        assert!(loaded.revoked, "回填的撤回消息必须标成已撤回");

        // 撤回是单向的：之后再来一次「未撤回」的回填不许把它翻回去
        // （回填响应比本地 revoke 推送旧是完全正常的顺序）。
        store
            .batch_upsert_remote_messages(uid, &[input(900001, false)])
            .remove(0)
            .expect("re-upsert");
        let again = store
            .get_message_by_id(uid, revoked_id)
            .expect("load again")
            .expect("still exists");
        assert!(again.revoked, "已撤回不许被一次回填清掉");

        // 没撤回的消息不该被误标。
        let normal_id = store
            .batch_upsert_remote_messages(uid, &[input(900002, false)])
            .remove(0)
            .expect("upsert normal")
            .message_id;
        assert!(
            !store
                .get_message_by_id(uid, normal_id)
                .expect("load normal")
                .expect("normal exists")
                .revoked
        );

        // 会话列表也要知道最后一条被撤回了，否则预览是空的：内容被服务端清空
        // （占位契约），而列表又不知道该显示「已撤回」——现网就是这样一条空预览。
        // 让撤回的这条成为时间线上最后一条（pts 更大）。
        let mut tail = input(900003, true);
        tail.pts = 30;
        tail.order_seq = 30;
        store
            .batch_upsert_remote_messages(uid, &[tail])
            .remove(0)
            .expect("upsert revoked tail");
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 900,
                    channel_type: 2,
                    channel_name: "revoked-tail".to_string(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 0,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 1_700_000_000_000,
                    last_local_message_id: 0,
                    last_msg_content: String::new(),
                    version: 1,
                    peer_user_id: None,
                },
            )
            .expect("upsert channel");
        let listed = store.list_channels(uid, 50, 0).expect("list channels");
        let row = listed
            .iter()
            .find(|c| c.channel_id == 900)
            .expect("channel listed");
        assert_eq!(row.last_message_type, Some(0));
        let single = store.get_channel_by_id(uid, 900).unwrap().unwrap();
        assert_eq!(single.last_message_type, row.last_message_type);
        assert!(single.last_message_is_revoked);
        assert!(
            row.last_message_is_revoked,
            "最后一条已撤回，会话列表必须知道（否则预览空白）",
        );
    }

    #[test]
    fn timeline_batch_matches_sequential_projection_and_rolls_back_with_receipts() {
        let uid = "120001";
        let row = |id: u64, sender, bump| {
            (
                UpsertRemoteMessageInput {
                    server_message_id: id,
                    pts: id as i64,
                    order_seq: id as i64,
                    channel_id: 444,
                    channel_type: 2,
                    from_uid: sender,
                    status: 2,
                    content: format!("body-{id}"),
                    timestamp: 1700000000000 + id as i64,
                    ..Default::default()
                },
                bump,
            )
        };
        let rows = [
            row(12, 333, true),
            row(11, 333, true),
            row(12, 333, true),
            row(15, 120001, true),
            row(14, 333, false),
            row(13, 333, true),
        ];
        for (keep, initial, expected, cumulative_writes) in [
            (0, 4, 7, [1, 2]),
            (0, i32::MAX, i32::MAX, [1, 2]),
            (10, 4, 7, [2, 8]), // duplicate 12 flushes the first run
            (12, 4, 1, [4, 10]), // reset through 12, then fold 15, 14, 13
        ] {
            let batch = test_store();
            let single = test_store();
            for store in [&batch, &single] {
                let conn = store.conn_for_user(uid).unwrap();
                conn.execute(
                    "INSERT INTO channel(channel_id,channel_type,unread_count,version)
                              VALUES(444,2,?1,7)",
                    [initial],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO channel_extra(channel_id,channel_type,keep_pts)
                              VALUES(444,2,?1)",
                    [keep],
                )
                .unwrap();
                conn.execute_batch(
                    "CREATE TEMP TABLE preview_writes(n INTEGER);
                     CREATE TEMP TRIGGER count_preview AFTER UPDATE OF last_local_message_id ON channel
                     BEGIN INSERT INTO preview_writes VALUES(1); END;
                     CREATE TEMP TRIGGER fail_receipt BEFORE INSERT ON message_extra
                     WHEN NEW.delivered_at=777 BEGIN SELECT RAISE(ABORT,'late failure'); END;",
                )
                .unwrap();
            }
            let state = |store: &LocalStore| {
                store.conn_for_user(uid).unwrap().query_row(
                "SELECT unread_count,last_local_message_id,last_msg_timestamp,last_msg_content,version
                 FROM channel WHERE channel_id=444", [],
                |r| Ok((r.get::<_,i32>(0)?, r.get::<_,i64>(1)?, r.get::<_,i64>(2)?,
                        r.get::<_,String>(3)?, r.get::<_,i64>(4)?))).unwrap()
            };
            assert!(batch
                .apply_timeline_with_receipts(uid, &rows, &[(11, 777)])
                .is_err());
            assert_eq!(batch.conn_for_user(uid).unwrap()
                .query_row("SELECT count(*) FROM message", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
            assert_eq!(batch.get_channel_by_id(uid, 444).unwrap().unwrap().unread_count, initial);
            for pass in 1..=2 {
                let applied = batch.apply_timeline_batch(uid, &rows).unwrap();
                let writes: usize = batch.conn_for_user(uid).unwrap()
                    .query_row("SELECT count(*) FROM preview_writes", [], |r| r.get(0)).unwrap();
                assert_eq!(writes, cumulative_writes[pass - 1]);
                for ((input, bump), got) in rows.iter().zip(applied) {
                    let want = single.apply_timeline_message(uid, input, *bump).unwrap();
                    assert_eq!(got.message.inserted_new, want.message.inserted_new);
                    assert_eq!(got.message.message_id, want.message.message_id);
                    assert_eq!(got.hydrate_peer, want.hydrate_peer);
                }
                assert_eq!(state(&batch), state(&single));
                assert_eq!(state(&batch).0, expected);
                assert_eq!(state(&batch).3, "body-15");
            }
        }
    }

    #[test]
    fn positive_cursor_folds_a_full_run_but_never_loses_a_reset() {
        let uid = "120001";
        let store = test_store();
        {
            let conn = store.conn_for_user(uid).unwrap();
            conn.execute_batch(
                "INSERT INTO channel(channel_id,channel_type,unread_count) VALUES(444,2,8);
                 INSERT INTO channel_extra(channel_id,channel_type,keep_pts) VALUES(444,2,100);
                 CREATE TEMP TABLE writes(n INTEGER);
                 CREATE TEMP TRIGGER preview AFTER UPDATE OF last_local_message_id ON channel
                 BEGIN INSERT INTO writes VALUES(NEW.unread_count); END;"
            ).unwrap();
        }
        let row = |id: u64| (UpsertRemoteMessageInput {
            server_message_id: id, pts: id as i64, order_seq: id as i64,
            channel_id: 444, channel_type: 2, from_uid: 333, status: 2,
            content: format!("body-{id}"), ..Default::default()
        }, true);
        let rows: Vec<_> = (101..101 + crate::timeline_batch::LIMIT as u64).rev().map(row).collect();
        store.apply_timeline_batch(uid, &rows).unwrap();
        let conn = store.conn_for_user(uid).unwrap();
        let (writes, unread): (i64, i64) = conn.query_row(
            "SELECT count(*),max(n) FROM writes", [], |r| Ok((r.get(0)?, r.get(1)?))
        ).unwrap();
        assert_eq!(writes, 1);
        assert_eq!(unread, 8 + rows.len() as i64);
        drop(conn);
        // Force the winner below the new cursor, then move above it in one transaction.
        store.conn_for_user(uid).unwrap().execute(
            "UPDATE channel_extra SET keep_pts=200 WHERE channel_id=444", []
        ).unwrap();
        store.apply_timeline_batch(uid, &[row(150), row(203), row(201)]).unwrap();
        assert_eq!(store.get_channel_by_id(uid, 444).unwrap().unwrap().unread_count, 2);
    }

    #[test]
    fn system_snapshot_and_live_tail_share_one_unread_slot() {
        let uid = "120001";
        let store = test_store();
        store.conn_for_user(uid).unwrap().execute_batch(
            "INSERT INTO channel(channel_id,channel_type,unread_count,version)
             VALUES(440,1,6,1),(441,1,4,1);
             INSERT INTO channel_extra(channel_id,channel_type,keep_pts) VALUES(441,1,2);"
        ).unwrap();
        let row = |channel: u64, pts: i64| (UpsertRemoteMessageInput {
            server_message_id: channel * 100 + pts as u64, pts, order_seq: pts,
            channel_id: channel, channel_type: 1, from_uid: crate::SYSTEM_ACCOUNT_UID,
            status: 2, content: "login".into(), timestamp: 1700000000000 + pts,
            ..Default::default()
        }, true);
        let count = |id| store.get_channel_by_id(uid, id).unwrap().unwrap().unread_count;
        store.apply_timeline_batch(uid, &[row(440,6)]).unwrap();
        assert_eq!(count(440), 6);
        store.apply_timeline_batch(uid, &[row(440,6),row(440,7)]).unwrap();
        assert_eq!(count(440), 7);
        store.apply_timeline_batch(uid, &[row(441,5)]).unwrap();
        assert_eq!(count(441), 4); // partial materialization must preserve baseline
        store.apply_timeline_batch(uid, &[row(441,6),row(441,7)]).unwrap();
        assert_eq!(count(441), 5);
    }

    #[test]
    fn timeline_batch_preserves_absent_cursor_and_mixed_channel_semantics() {
        let uid = "120001";
        let store = test_store();
        let row = |id, channel, pts| (UpsertRemoteMessageInput {
            server_message_id: id, pts, order_seq: id as i64, channel_id: channel,
            channel_type: 2, from_uid: 333, status: 2, content: format!("body-{id}"),
            timestamp: 1700000000000 + id as i64, ..Default::default()
        }, true);
        store.conn_for_user(uid).unwrap().execute_batch(
            "INSERT INTO channel(channel_id,channel_type,unread_count,version)
             VALUES(444,2,0,1),(445,2,0,2);"
        ).unwrap();
        // Absent keep_pts differs from keep_pts=0 for unsequenced messages.
        store.apply_timeline_batch(uid, &[row(7,444,0),row(8,444,1)]).unwrap();
        store.apply_timeline_batch(uid, &[row(9,445,1),row(10,444,2)]).unwrap();
        store.apply_timeline_batch(uid, &[row(12,444,4),row(11,444,3)]).unwrap();
        let first = store.get_channel_by_id(uid, 444).unwrap().unwrap();
        assert_eq!(first.unread_count, 5);
        assert_eq!(first.last_msg_content, "body-12");
        assert_eq!(store.get_channel_by_id(uid,445).unwrap().unwrap().unread_count, 1);
    }

    #[test]
    fn a_late_timeline_failure_rolls_back_earlier_rows_and_their_unread_counts() {
        let store = test_store();
        let uid = "120001";
        let row = |id: u64| (UpsertRemoteMessageInput {
            server_message_id: id, pts: id as i64, order_seq: id as i64,
            channel_id: 444, channel_type: 2, from_uid: 333, status: 2,
            content: format!("body-{id}"), timestamp: 1700000000000 + id as i64,
            ..Default::default()
        }, true);
        store.conn_for_user(uid).unwrap().execute_batch(
            "CREATE TRIGGER reject_late BEFORE INSERT ON message WHEN NEW.server_message_id=12
             BEGIN SELECT RAISE(ABORT, 'reject late'); END;"
        ).unwrap();
        let batch = [row(11), row(12), row(13)];
        assert!(matches!(store.apply_timeline_batch(uid, &batch),
            Err(crate::Error::Storage(s)) if s.contains("reject late")));
        assert!(store.get_channel_by_id(uid, 444).unwrap().is_none());
        let conn = store.conn_for_user(uid).unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM message", [], |r| r.get::<_,i64>(0)).unwrap(), 0);
        conn.execute_batch("DROP TRIGGER reject_late").unwrap();
        drop(conn);
        store.conn_for_user(uid).unwrap().execute_batch(
            "CREATE TEMP TRIGGER reject_receipt BEFORE INSERT ON message_extra
             WHEN NEW.delivered_at=777 BEGIN SELECT RAISE(ABORT,'reject receipt'); END;"
        ).unwrap();
        assert!(store.apply_timeline_with_receipts(uid, &batch, &[(11, 20), (12, 777)]).is_err());
        assert!(store.get_channel_by_id(uid, 444).unwrap().is_none());
        assert!(store.apply_timeline_with_receipts(uid, &batch, &[(11, 20); 14]).is_err());
        let (first, delivered) = store.apply_timeline_with_receipts(
            uid, &batch, &[(11, 20), (11, 21), (12, 22)],
        ).unwrap();
        assert!(matches!(&delivered[..], [Some(_), None, Some(_)]));
        assert!(first.iter().all(|r| r.message.inserted_new));
        let replay = store.apply_timeline_batch(uid, &batch).unwrap();
        assert!(replay.iter().all(|r| !r.message.inserted_new));
        let channel = store.get_channel_by_id(uid, 444).unwrap().unwrap();
        assert_eq!(channel.unread_count, 3);
        assert_eq!(channel.last_msg_content, "body-13");
        let too_many = vec![row(14); crate::timeline_batch::LIMIT + 1];
        assert!(store.apply_timeline_batch(uid, &too_many).is_err());
    }

    #[test]
    fn timeline_projection_rolls_back_message_and_replay_preserves_channel() {
        let store = test_store();
        let uid = "10004";
        let mut input = UpsertRemoteMessageInput {
            server_message_id: 700001, local_message_id: 0, channel_id: 200, channel_type: 1,
            timestamp: 1_700_000_000_000, from_uid: 12345, message_type: 0,
            content: "first".into(), status: 2, pts: 100, setting: 0, order_seq: 100,
            searchable_word: "first".into(), extra: "{}".into(), mime_type: None,
            timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
            revoked: false,
        };
        store.conn_for_user(uid).unwrap().execute_batch(
            "INSERT INTO channel(channel_id, channel_type, top, mute, version, peer_user_id)
             VALUES (200,1,1,1,42,12345);
             CREATE TRIGGER reject_preview BEFORE UPDATE ON channel
             BEGIN SELECT RAISE(ABORT, 'reject preview'); END;"
        ).unwrap();
        assert!(matches!(store.apply_timeline_message(uid,&input,true),
                         Err(crate::Error::Storage(s)) if s.contains("reject preview")));
        {
            let conn = store.conn_for_user(uid).unwrap();
            let count:i64 = conn.query_row("SELECT COUNT(*) FROM message",[],|r|r.get(0)).unwrap();
            assert_eq!(count,0);
            conn.execute_batch("DROP TRIGGER reject_preview;").unwrap();
        }
        let first = store.apply_timeline_message(uid,&input,true).unwrap();
        assert!(first.message.inserted_new && first.hydrate_peer.is_none());
        let duplicate = store.apply_timeline_message(uid,&input,true).unwrap();
        assert!(!duplicate.message.inserted_new);
        assert_eq!(first.message.message_id,duplicate.message.message_id);
        input.server_message_id += 1;
        input.pts = 90;
        input.order_seq = 90;
        input.content = "older".into();
        store.apply_timeline_message(uid,&input,false).unwrap();
        {
            let conn=store.conn_for_user(uid).unwrap();
            let row:(String,i64,i64,i64,i64,i64)=conn.query_row(
                "SELECT last_msg_content,unread_count,version,top,mute,peer_user_id
                 FROM channel WHERE channel_id=200",[],
                |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)),
            ).unwrap();
            assert_eq!(row,("first".into(),1,42,1,1,12345));
        }
        input.server_message_id += 1;
        input.channel_id = 201;
        store.conn_for_user(uid).unwrap().execute_batch(
            "CREATE TRIGGER reject_new BEFORE INSERT ON channel
             BEGIN SELECT RAISE(ABORT, 'reject new'); END;"
        ).unwrap();
        assert!(matches!(store.apply_timeline_message(uid, &input, true),
            Err(crate::Error::Storage(s)) if s.contains("reject new")));
        store.conn_for_user(uid).unwrap().execute_batch("DROP TRIGGER reject_new;").unwrap();
        let retry = store.apply_timeline_message(uid, &input, true).unwrap();
        assert!(retry.message.inserted_new);
        assert_eq!(retry.hydrate_peer, Some(12345));
        assert!(store.apply_timeline_message(uid, &input, true).unwrap().hydrate_peer.is_none());
        let conn = store.conn_for_user(uid).unwrap();
        let row: (i64, i64) = conn.query_row(
            "SELECT unread_count,peer_user_id FROM channel WHERE channel_id=201", [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(row, (1, 12345));
        conn.execute_batch("UPDATE channel SET is_deleted=1,version=2 WHERE channel_id=201").unwrap();
        drop(conn);
        input.timestamp += 1000;
        input.server_message_id += 1;
        input.pts += 1;
        store.apply_timeline_message(uid, &input, true).unwrap();
        assert!(store.get_channel_by_id(uid, 201).unwrap().is_none());
    }

    #[test]
    fn upsert_remote_message_is_idempotent_by_server_message_id() {
        let store = test_store();
        let uid = "10004";

        let first = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 700001,
                    local_message_id: 0,
                    channel_id: 200,
                    channel_type: 1,
                    timestamp: 1_700_000_000_000,
                    from_uid: 12345,
                    message_type: 0,
                    content: "first".to_string(),
                    status: 2,
                    pts: 100,
                    setting: 0,
                    order_seq: 100,
                    searchable_word: "first".to_string(),
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("upsert first")
            .message_id;
        let loaded_first = store
            .get_message_by_id(uid, first)
            .expect("load first")
            .expect("first exists");
        assert_eq!(loaded_first.server_message_id, Some(700001));
        assert_eq!(loaded_first.content, "first");

        let second = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 700001,
                    local_message_id: 111,
                    channel_id: 200,
                    channel_type: 1,
                    timestamp: 1_700_000_000_100,
                    from_uid: 12345,
                    message_type: 0,
                    content: "updated".to_string(),
                    status: 3,
                    pts: 101,
                    setting: 1,
                    order_seq: 101,
                    searchable_word: "updated".to_string(),
                    extra: "{\"k\":1}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("upsert second")
            .message_id;
        assert_eq!(
            first, second,
            "same server_message_id should update same row"
        );

        let loaded_second = store
            .get_message_by_id(uid, second)
            .expect("load second")
            .expect("second exists");
        assert_eq!(loaded_second.content, "updated");
        assert_eq!(loaded_second.status, 3);
    }

    #[test]
    fn upsert_remote_message_prefers_self_local_message_id_for_merge() {
        let store = test_store();
        let uid = "100001087";
        let local_message_id = 545600001u64;
        let channel_id = 1112u64;

        let local_row_id = store
            .create_local_message(
                uid,
                &NewMessage {
                    channel_id,
                    channel_type: 1,
                    from_uid: 100001087,
                    message_type: 0,
                    content: "pending".to_string(),
                    searchable_word: "pending".to_string(),
                    setting: 0,
                    extra: "{}".to_string(),
                    mime_type: None,
                    media_downloaded: false,
                    thumb_status: 0,
                },
                local_message_id,
            )
            .expect("create local self message");

        let merged_row_id = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 9001001,
                    local_message_id,
                    channel_id,
                    channel_type: 1,
                    timestamp: 1_700_000_000_100,
                    from_uid: 100001087,
                    message_type: 0,
                    content: "pending".to_string(),
                    status: 2,
                    pts: 100,
                    setting: 0,
                    order_seq: 100,
                    searchable_word: "pending".to_string(),
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("merge self echo")
            .message_id;

        assert_eq!(
            merged_row_id, local_row_id,
            "must update existing local row"
        );

        let second_device_row_id = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 9001002,
                    local_message_id: 545600099,
                    channel_id,
                    channel_type: 1,
                    timestamp: 1_700_000_000_200,
                    from_uid: 100001087,
                    message_type: 0,
                    content: "from other device".to_string(),
                    status: 2,
                    pts: 101,
                    setting: 0,
                    order_seq: 101,
                    searchable_word: "other".to_string(),
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("insert self message from another device")
            .message_id;

        assert_ne!(
            second_device_row_id, local_row_id,
            "different local_message_id should insert another row"
        );

        let all = store
            .list_messages(uid, channel_id, 1, 50, 0)
            .expect("list messages");
        assert_eq!(all.len(), 2);
        assert_eq!(
            all.iter()
                .filter(|m| m.server_message_id == Some(9001001))
                .count(),
            1
        );
        assert_eq!(
            all.iter()
                .filter(|m| m.server_message_id == Some(9001002))
                .count(),
            1
        );
    }

    /// spec §5：本地 around 窗口 = 显示排序下 anchor 前后各 N 条（乱序落库不影响窗口）。
    #[test]
    fn list_messages_around_returns_sorted_window() {
        let store = test_store();
        let uid = "10013";
        let channel_id = 9501;
        let channel_type = 1;

        // 乱序落库 pts 1..=7
        for pts in [4_i64, 1, 6, 2, 7, 3, 5] {
            store
                .upsert_remote_message_with_result(
                    uid,
                    &UpsertRemoteMessageInput {
                        server_message_id: 99500 + pts as u64,
                        local_message_id: 0,
                        channel_id,
                        channel_type,
                        timestamp: 1_700_000_100_000 + pts,
                        from_uid: 20001,
                        message_type: 1,
                        content: format!("{{\"content\":\"w{}\"}}", pts),
                        status: 2,
                        pts,
                        setting: 0,
                        order_seq: pts,
                        searchable_word: String::new(),
                        extra: String::new(),
                        mime_type: None,
                        revoked: false,
                        timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    },
                )
                .expect("upsert");
        }

        // anchor=pts4，before 2 / after 2 → [2,3,4,5,6]
        let win = store
            .list_messages_around(uid, channel_id, channel_type, 99504, 2, 2)
            .expect("around window");
        let ptss: Vec<i64> = win
            .iter()
            .map(|m| m.pts.map(|p| p as i64).unwrap_or(0))
            .collect();
        assert_eq!(ptss, vec![2, 3, 4, 5, 6]);

        // 边界：anchor=pts1 无 before
        let win = store
            .list_messages_around(uid, channel_id, channel_type, 99501, 2, 2)
            .expect("head window");
        let ptss: Vec<i64> = win
            .iter()
            .map(|m| m.pts.map(|p| p as i64).unwrap_or(0))
            .collect();
        assert_eq!(ptss, vec![1, 2, 3]);

        // anchor 本地不存在 → 空
        let win = store
            .list_messages_around(uid, channel_id, channel_type, 99599, 2, 2)
            .expect("missing anchor");
        assert!(win.is_empty());
    }

    /// SDK-HISTORY-3（MESSAGE_HISTORY spec §2.5）：显示排序权威 = (pts, server_message_id)，
    /// pending（无 server_message_id）按本地序排在最新端；乱序落库不影响显示顺序。
    #[test]
    fn list_messages_orders_by_pts_with_pending_on_top() {
        let store = test_store();
        let uid = "10012";
        let channel_id = 9401;
        let channel_type = 1;

        // 故意乱序落库：先 pts=30，再 pts=10，再 pts=20（模拟 around 回填的历史孤岛）
        for (server_id, pts) in [(89430_u64, 30_i64), (89410, 10), (89420, 20)] {
            store
                .upsert_remote_message_with_result(
                    uid,
                    &UpsertRemoteMessageInput {
                        server_message_id: server_id,
                        local_message_id: 0,
                        channel_id,
                        channel_type,
                        timestamp: 1_700_000_000_000 + pts,
                        from_uid: 20001,
                        message_type: 1,
                        content: format!("{{\"content\":\"m{}\"}}", pts),
                        status: 2,
                        pts,
                        setting: 0,
                        order_seq: pts,
                        searchable_word: String::new(),
                        extra: String::new(),
                        mime_type: None,
                        revoked: false,
                        timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    },
                )
                .expect("upsert remote message");
        }

        // pending：本地新发、尚无 server_message_id/pts —— 必须排在最新端
        let pending_id = store
            .create_local_message(
                uid,
                &NewMessage {
                    channel_id,
                    channel_type,
                    from_uid: 10012,
                    message_type: 1,
                    content: "{\"content\":\"pending\"}".to_string(),
                    searchable_word: String::new(),
                    setting: 0,
                    extra: String::new(),
                    mime_type: None,
                    media_downloaded: false,
                    thumb_status: 0,
                },
                0,
            )
            .expect("create pending");

        let page = store
            .list_messages(uid, channel_id, channel_type, 10, 0)
            .expect("list messages");
        // list_messages 返回 DESC（最新在前）：pending, pts30, pts20, pts10
        let ids: Vec<u64> = page.iter().map(|m| m.message_id).collect();
        assert_eq!(ids[0], pending_id, "pending must sort to the newest end");
        let ptss: Vec<i64> = page
            .iter()
            .skip(1)
            .map(|m| m.pts.map(|p| p as i64).unwrap_or(0))
            .collect();
        assert_eq!(
            ptss,
            vec![30, 20, 10],
            "acked messages must order by pts DESC"
        );

        // ack 回填 pts 后 pending 归位到 pts 序（40 > 30 仍在最前）
        store
            .mark_message_sent(uid, pending_id, 89440, 40)
            .expect("ack pending");
        let page = store
            .list_messages(uid, channel_id, channel_type, 10, 0)
            .expect("list after ack");
        let ptss: Vec<i64> = page
            .iter()
            .map(|m| m.pts.map(|p| p as i64).unwrap_or(0))
            .collect();
        assert_eq!(ptss, vec![40, 30, 20, 10]);
    }

    #[test]
    fn upsert_remote_message_ignores_out_of_order_replay() {
        let store = test_store();
        let uid = "10006";

        let row_id = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 800001,
                    local_message_id: 0,
                    channel_id: 300,
                    channel_type: 1,
                    timestamp: 1_700_000_000_500,
                    from_uid: 22334,
                    message_type: 0,
                    content: "newer".to_string(),
                    status: 2,
                    pts: 300,
                    setting: 0,
                    order_seq: 300,
                    searchable_word: "newer".to_string(),
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("insert newer")
            .message_id;

        let same_row = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 800001,
                    local_message_id: 0,
                    channel_id: 300,
                    channel_type: 1,
                    timestamp: 1_700_000_000_100,
                    from_uid: 22334,
                    message_type: 0,
                    content: "older".to_string(),
                    status: 1,
                    pts: 200,
                    setting: 0,
                    order_seq: 200,
                    searchable_word: "older".to_string(),
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("replay older")
            .message_id;
        assert_eq!(row_id, same_row);

        let loaded = store
            .get_message_by_id(uid, row_id)
            .expect("load row")
            .expect("row exists");
        assert_eq!(loaded.content, "newer");
        assert_eq!(loaded.status, 2);
    }

    #[test]
    fn list_messages_by_channel() {
        let store = test_store();
        let uid = "10005";
        let mut input = NewMessage {
            channel_id: 100,
            channel_type: 1,
            from_uid: 200,
            message_type: 1,
            content: "hello-1".to_string(),
            searchable_word: "hello".to_string(),
            setting: 0,
            extra: "{}".to_string(),
            mime_type: None,
            media_downloaded: false,
            thumb_status: 0,
        };
        let m1 = store
            .create_local_message(uid, &input, 0)
            .expect("create message 1");
        input.content = "hello-2".to_string();
        let m2 = store
            .create_local_message(uid, &input, 0)
            .expect("create message 2");
        input.channel_id = 101;
        input.content = "other-channel".to_string();
        let _m3 = store
            .create_local_message(uid, &input, 0)
            .expect("create message 3");

        let page = store
            .list_messages(uid, 100, 1, 20, 0)
            .expect("list messages");
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].message_id, m2);
        assert_eq!(page[1].message_id, m1);
    }

    #[test]
    fn unread_count_lifecycle() {
        let store = test_store();
        let uid = "10006";
        let uid_num = uid.parse::<u64>().expect("uid parse");
        let channel_id = 500_u64;
        let channel_type = 1_i32;
        store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 950001,
                    local_message_id: 0,
                    channel_id,
                    channel_type,
                    timestamp: 1_700_000_000_000,
                    from_uid: 200,
                    message_type: 1,
                    content: "hello-unread".to_string(),
                    status: 2,
                    searchable_word: "hello-unread".to_string(),
                    setting: 0,
                    pts: 100,
                    order_seq: 100,
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("insert message 1");
        store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 950002,
                    local_message_id: 0,
                    channel_id,
                    channel_type,
                    timestamp: 1_700_000_000_001,
                    from_uid: uid_num,
                    message_type: 1,
                    content: "self-sent".to_string(),
                    status: 2,
                    searchable_word: "self-sent".to_string(),
                    setting: 0,
                    pts: 101,
                    order_seq: 101,
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("insert self message");

        store
            .project_channel_read_cursor(uid, channel_id, channel_type, 0)
            .expect("project unread");
        let unread1 = store
            .get_channel_unread_count(uid, channel_id, channel_type)
            .expect("get unread");
        assert_eq!(unread1, 0);

        store
            .project_channel_read_cursor(uid, channel_id, channel_type, 100)
            .expect("project read to 100");
        let unread2 = store
            .get_channel_unread_count(uid, channel_id, channel_type)
            .expect("get unread2");
        assert_eq!(unread2, 0);

        store
            .project_channel_read_cursor(uid, channel_id, channel_type, 90)
            .expect("project stale 90");
        let unread3 = store
            .get_channel_unread_count(uid, channel_id, channel_type)
            .expect("get unread3");
        assert_eq!(unread3, 0);

        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 501,
                    channel_type: 1,
                    channel_name: "c-501".to_string(),
                    channel_remark: "".to_string(),
                    avatar: "".to_string(),
                    unread_count: 5,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 0,
                    last_local_message_id: 0,
                    last_msg_content: "".to_string(),
                    version: 1,
                    peer_user_id: None,
                },
            )
            .expect("upsert channel 501");
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 502,
                    channel_type: 1,
                    channel_name: "c-502".to_string(),
                    channel_remark: "".to_string(),
                    avatar: "".to_string(),
                    unread_count: 8,
                    top: 0,
                    mute: 1,
                    last_msg_timestamp: 0,
                    last_local_message_id: 0,
                    last_msg_content: "".to_string(),
                    version: 1,
                    peer_user_id: None,
                },
            )
            .expect("upsert channel 502");
        let total_all = store
            .get_total_unread_count(uid, false)
            .expect("get total unread all");
        let total_no_mute = store
            .get_total_unread_count(uid, true)
            .expect("get total unread exclude muted");
        assert_eq!(total_all, 13);
        assert_eq!(total_no_mute, 5);
    }

    #[test]
    fn cursor_page_rolls_back_and_preserves_the_highest_read() {
        let store = test_store();
        let uid = "10007001";
        let rows = [(9, 2, 21), (9, 2, 11), (10, 2, 18)];
        store.conn_for_user(uid).unwrap().execute_batch(
            "CREATE TRIGGER fail_tail BEFORE INSERT ON channel_extra WHEN NEW.channel_id=10
             BEGIN SELECT RAISE(ABORT, 'tail'); END;"
        ).unwrap();
        assert!(store.project_read_page(uid, &rows).is_err());
        let read = || store.conn_for_user(uid).unwrap().query_row(
            "SELECT COALESCE(MAX(keep_pts),0) FROM channel_extra WHERE channel_id=9", [],
            |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(read(), 0);
        store.conn_for_user(uid).unwrap().execute_batch("DROP TRIGGER fail_tail").unwrap();
        store.project_read_page(uid, &rows).unwrap();
        assert_eq!(read(), 21);
    }

    #[test]
    fn project_channel_read_cursor_is_precise_and_monotonic() {
        let store = test_store();
        let uid = "10007001";
        let uid_num = uid.parse::<u64>().expect("uid parse");
        let channel_id = 700_u64;
        let channel_type = 1_i32;

        // 会话行来自 channel 实体同步，不是 cursor 投影建出来的（见
        // cursor_projection_never_materializes_a_channel_row）。这里先把实体落地，
        // 才是真实链路上 unread 投影发生的前提。
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id,
                    channel_type,
                    channel_name: "c-700".to_string(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 3,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 0,
                    last_local_message_id: 0,
                    last_msg_content: String::new(),
                    version: 1,
                    peer_user_id: None,
                },
            )
            .expect("upsert channel 700");

        let m1 = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 970001,
                    local_message_id: 0,
                    channel_id,
                    channel_type,
                    timestamp: 1_700_000_000_001,
                    from_uid: 20001,
                    message_type: 1,
                    content: "m1".to_string(),
                    status: 2,
                    searchable_word: "m1".to_string(),
                    setting: 0,
                    pts: 10,
                    order_seq: 10,
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("insert m1")
            .message_id;
        let m2 = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 970002,
                    local_message_id: 0,
                    channel_id,
                    channel_type,
                    timestamp: 1_700_000_000_002,
                    from_uid: 20001,
                    message_type: 1,
                    content: "m2".to_string(),
                    status: 2,
                    searchable_word: "m2".to_string(),
                    setting: 0,
                    pts: 20,
                    order_seq: 20,
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("insert m2")
            .message_id;
        let m3 = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 970003,
                    local_message_id: 0,
                    channel_id,
                    channel_type,
                    timestamp: 1_700_000_000_003,
                    from_uid: 20001,
                    message_type: 1,
                    content: "m3".to_string(),
                    status: 2,
                    searchable_word: "m3".to_string(),
                    setting: 0,
                    pts: 30,
                    order_seq: 30,
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("insert m3")
            .message_id;
        let m4_self = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 970004,
                    local_message_id: 0,
                    channel_id,
                    channel_type,
                    timestamp: 1_700_000_000_004,
                    from_uid: uid_num,
                    message_type: 1,
                    content: "self".to_string(),
                    status: 2,
                    searchable_word: "self".to_string(),
                    setting: 0,
                    pts: 40,
                    order_seq: 40,
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("insert self")
            .message_id;

        store
            .project_channel_read_cursor(uid, channel_id, channel_type, 20)
            .expect("project read pts=20");
        assert_eq!(
            store
                .get_channel_unread_count(uid, channel_id, channel_type)
                .expect("unread after pts=20"),
            1
        );

        let m1_extra = store
            .get_message_extra(uid, m1)
            .expect("extra m1")
            .expect("extra m1 exists");
        let m2_extra = store
            .get_message_extra(uid, m2)
            .expect("extra m2")
            .expect("extra m2 exists");
        let m3_extra = store.get_message_extra(uid, m3).expect("extra m3");
        let m4_extra = store.get_message_extra(uid, m4_self).expect("extra m4");
        assert_eq!(m1_extra.readed, 1);
        assert_eq!(m2_extra.readed, 1);
        assert!(m3_extra.is_none());
        assert!(m4_extra.is_none());

        store
            .project_channel_read_cursor(uid, channel_id, channel_type, 10)
            .expect("project stale read pts=10");
        let extra_after_stale = store
            .get_channel_extra(uid, channel_id, channel_type)
            .expect("get extra after stale")
            .expect("channel extra exists");
        assert_eq!(extra_after_stale.keep_pts, 20);
        assert_eq!(
            store
                .get_channel_unread_count(uid, channel_id, channel_type)
                .expect("unread after stale pts=10"),
            1
        );

        store
            .project_channel_read_cursor(uid, channel_id, channel_type, 30)
            .expect("project read pts=30");
        assert_eq!(
            store
                .get_channel_unread_count(uid, channel_id, channel_type)
                .expect("unread after pts=30"),
            0
        );
        let m3_after = store
            .get_message_extra(uid, m3)
            .expect("extra m3 after")
            .expect("extra m3 after exists");
        assert_eq!(m3_after.readed, 1);
    }

    /// 写入侧修好之后，已经躺在老用户设备上的裸行还得清掉，否则列表看起来跟没修一样。
    /// 会话列表的主数据源是 channel 表（CLIENT_UI_SPEC §3.1），会话行只能由 channel 实体
    /// 同步创建。read cursor 是读状态 projection（READ_STATUS_SPEC §6），不许拿它去物化会话。
    ///
    /// 这条曾经是线上现象：某账号在服务端 `privchat_user_channels` 里 0 行（不再属于任何
    /// 频道），但 `privchat_channel_read_cursor` 还留着 8 行历史游标。游标同步下来后，投影
    /// 里的 `INSERT ... ON CONFLICT` 给每条游标造了一个只有 id/type/unread 的裸 channel 行，
    /// 列表上就是 8 条无名、无头像、点不开的会话。
    #[test]
    fn cursor_projection_never_materializes_a_channel_row() {
        let store = test_store();
        let uid = "10007002";
        let channel_id = 7002_u64;
        let channel_type = 1_i32;

        store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 970201,
                    local_message_id: 0,
                    channel_id,
                    channel_type,
                    timestamp: 1_700_000_000_001,
                    from_uid: 20002,
                    message_type: 1,
                    content: "orphan".to_string(),
                    status: 2,
                    searchable_word: "orphan".to_string(),
                    setting: 0,
                    pts: 10,
                    order_seq: 10,
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("insert orphan message");

        store
            .project_channel_read_cursor(uid, channel_id, channel_type, 10)
            .expect("project cursor without channel entity");

        let listed = store.list_channels(uid, 50, 0).expect("list channels");
        assert!(
            listed.iter().all(|c| c.channel_id != channel_id),
            "没有 channel 实体的频道不该出现在会话列表里，实际列出了 {:?}",
            listed.iter().map(|c| c.channel_id).collect::<Vec<_>>()
        );

        // 读水位仍然落了盘：实体到达时接着用，不是丢状态换干净。
        let extra = store
            .get_channel_extra(uid, channel_id, channel_type)
            .expect("get channel extra")
            .expect("channel extra exists");
        assert_eq!(extra.keep_pts, 10);
    }

    /// 零消息 DM 不进会话列表，且没有消息就没有排序位置（spec MESSAGE_HISTORY §16）。
    ///
    /// 生产实测的形状：新装 App 后全量同步把每个频道的 `updated_at` 刷成「现在」，
    /// 而排序键兜底到 `updated_at`，于是 11 个从来没说过话的 DM 集体排到列表顶端、
    /// 一条预览都没有——看起来完全像「聊天记录没加载出来」，实际服务端本来就是空的。
    #[test]
    fn empty_dm_stays_out_of_the_channel_list() {
        let store = test_store();
        let uid = "10011";
        let mut upsert = |channel_id: u64, channel_type: i32, ts: i64, name: &str| {
            store
                .upsert_channel(
                    uid,
                    &UpsertChannelInput {
                        channel_id,
                        channel_type,
                        channel_name: name.to_string(),
                        channel_remark: String::new(),
                        avatar: String::new(),
                        unread_count: 0,
                        top: 0,
                        mute: 0,
                        last_msg_timestamp: ts,
                        last_local_message_id: 0,
                        last_msg_content: if ts > 0 {
                            "hi".to_string()
                        } else {
                            String::new()
                        },
                        version: 1,
                        peer_user_id: None,
                    },
                )
                .expect("upsert channel");
        };

        // 有过消息的 DM：留在列表里。
        upsert(1, 1, 1_700_000_000_000, "dm-with-history");
        // 从来没有消息的 DM（好友通过后建出来的空会话）：不进列表。
        upsert(2, 1, 0, "dm-empty");
        // 没人说过话的群：仍然要能看见，否则刚被拉进的群没有任何入口。
        upsert(3, 2, 0, "group-empty");

        let listed = store.list_channels(uid, 50, 0).expect("list channels");
        let ids: Vec<u64> = listed.iter().map(|c| c.channel_id).collect();
        assert!(ids.contains(&1), "有历史的 DM 必须在列表里");
        assert!(!ids.contains(&2), "零消息 DM 不进会话列表");
        assert!(ids.contains(&3), "零消息群仍然要有入口");

        // 空群没有最后消息时间，不许拿行的写入时间冒充。
        let empty_group = listed
            .iter()
            .find(|c| c.channel_id == 3)
            .expect("group listed");
        assert_eq!(
            empty_group.last_msg_timestamp, 0,
            "没有消息就没有时间，不能兜底到 updated_at",
        );
    }

    #[test]
    fn upsert_and_list_channels() {
        let store = test_store();
        let uid = "10007";
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 9001,
                    channel_type: 2,
                    channel_name: "group-9001".to_string(),
                    channel_remark: "remark-9001".to_string(),
                    avatar: "https://example/avatar.png".to_string(),
                    unread_count: 3,
                    top: 1,
                    mute: 0,
                    last_msg_timestamp: 123456789,
                    last_local_message_id: 42,
                    last_msg_content: "last-msg".to_string(),
                    version: 1001,
                    peer_user_id: None,
                },
            )
            .expect("upsert channel");

        let row = store
            .get_channel_by_id(uid, 9001)
            .expect("get channel")
            .expect("channel exists");
        assert_eq!(row.channel_id, 9001);
        assert_eq!(row.channel_type, 2);
        assert_eq!(row.channel_name, "group-9001");
        assert_eq!(row.unread_count, 3);
        assert_eq!(row.version, 1001);

        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 9001,
                    channel_type: 2,
                    channel_name: "stale-group".to_string(),
                    channel_remark: "stale-remark".to_string(),
                    avatar: "https://example/stale.png".to_string(),
                    unread_count: 99,
                    top: 0,
                    mute: 1,
                    last_msg_timestamp: 1,
                    last_local_message_id: 1,
                    last_msg_content: "stale".to_string(),
                    version: 1000,
                    peer_user_id: None,
                },
            )
            .expect("upsert stale channel");

        let row = store
            .get_channel_by_id(uid, 9001)
            .expect("get channel after stale upsert")
            .expect("channel still exists");
        assert_eq!(row.channel_name, "group-9001");
        assert_eq!(row.unread_count, 3);
        assert_eq!(row.top, 1);
        assert_eq!(row.mute, 0);
        assert_eq!(row.version, 1001);

        let page = store.list_channels(uid, 20, 0).expect("list channels");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].channel_id, 9001);
    }

    /// 撤回一条未读消息后，角标要跟着少一。
    ///
    /// 会话里两条别人发的未读消息，撤回其中一条 → 角标必须从 2 变 1。撤回后的消息
    /// 点进去只剩「消息已撤回」，没有任何东西可读，角标却还在催人。
    #[test]
    fn revoking_an_unread_message_drops_it_from_the_badge() {
        let store = test_store();
        let uid = "10101";
        let channel_id = 610_u64;
        let channel_type = 1_i32;

        for (server_id, pts) in [(960001_u64, 100_i64), (960002, 101)] {
            store
                .upsert_remote_message_with_result(
                    uid,
                    &UpsertRemoteMessageInput {
                        server_message_id: server_id,
                        local_message_id: 0,
                        channel_id,
                        channel_type,
                        timestamp: 1_700_000_000_000 + pts,
                        from_uid: 200,
                        message_type: 1,
                        content: format!("peer-{server_id}"),
                        status: 2,
                        searchable_word: String::new(),
                        setting: 0,
                        pts,
                        order_seq: pts,
                        extra: "{}".to_string(),
                        timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                        mime_type: None,
                        revoked: false,
                    },
                )
                .expect("insert peer message");
        }

        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id,
                    channel_type,
                    channel_name: "peer".to_string(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 2,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 0,
                    last_local_message_id: 0,
                    last_msg_content: String::new(),
                    version: 1,
                    peer_user_id: Some(200),
                },
            )
            .expect("upsert channel");

        store
            .set_message_revoke_by_server_message_id(uid, 960002, true, Some(200))
            .expect("revoke message");

        let unread = store
            .get_channel_unread_count(uid, channel_id, channel_type)
            .expect("unread after revoke");
        assert_eq!(
            unread, 1,
            "撤回了一条未读消息，角标却没减——用户点进去只会看到「消息已撤回」，没有东西可读"
        );
    }

    /// 同一条撤回事件重放，角标不能越减越少。
    ///
    /// `set_message_revoke_by_server_message_id` 的 UPDATE 没有「已撤回就跳过」的守卫，
    /// 重放时照样报告更新成功。所以这里必须是重算而不是减一——减一会在每次重放时
    /// 再扣一次，把本该保留的未读一路啃到 0。
    #[test]
    fn replaying_the_same_revoke_does_not_keep_eating_the_badge() {
        let store = test_store();
        let uid = "10102";
        let channel_id = 611_u64;
        let channel_type = 1_i32;

        for (server_id, pts) in [(970001_u64, 100_i64), (970002, 101), (970003, 102)] {
            store
                .upsert_remote_message_with_result(
                    uid,
                    &UpsertRemoteMessageInput {
                        server_message_id: server_id,
                        local_message_id: 0,
                        channel_id,
                        channel_type,
                        timestamp: 1_700_000_000_000 + pts,
                        from_uid: 200,
                        message_type: 1,
                        content: format!("peer-{server_id}"),
                        status: 2,
                        searchable_word: String::new(),
                        setting: 0,
                        pts,
                        order_seq: pts,
                        extra: "{}".to_string(),
                        timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                        mime_type: None,
                        revoked: false,
                    },
                )
                .expect("insert peer message");
        }

        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id,
                    channel_type,
                    channel_name: "peer".to_string(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 3,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 0,
                    last_local_message_id: 0,
                    last_msg_content: String::new(),
                    version: 1,
                    peer_user_id: Some(200),
                },
            )
            .expect("upsert channel");

        for _ in 0..4 {
            store
                .set_message_revoke_by_server_message_id(uid, 970003, true, Some(200))
                .expect("revoke message");
        }

        let unread = store
            .get_channel_unread_count(uid, channel_id, channel_type)
            .expect("unread after repeated revoke");
        assert_eq!(
            unread, 2,
            "同一条撤回被重放了 4 次，角标被多扣了——剩下两条没读的消息不该因此消失"
        );
    }

    #[test]
    fn bootstrap_badge_requires_a_matching_fresh_covered_head() {
        let store = test_store();
        let uid = "10017";
        let row = crate::AntiEntropyObservation {
            key: (3901, 2), local_pts: 0, server_pts: Some(10),
        };
        store.upsert_channel(uid, &UpsertChannelInput {
            channel_id: 3901, channel_type: 2, channel_name: "team".into(),
            channel_remark: String::new(), avatar: String::new(), unread_count: 3,
            top: 0, mute: 0, last_msg_timestamp: 10, last_local_message_id: 0,
            last_msg_content: "preview".into(), version: 1, peer_user_id: None,
        }).unwrap();
        let clear = |obs| store.clear_covered_bootstrap_badges(uid, &[obs]).unwrap();
        assert!(clear(row.clone()).is_empty());
        store.upsert_channel_extra(uid, &UpsertChannelExtraInput {
            channel_id: 3901, channel_type: 2, browse_to: 10, keep_pts: 10,
            keep_offset_y: 0, draft: String::new(), draft_updated_at: 0,
        }).unwrap();
        for head in [None, Some(0), Some(11), Some(u64::MAX)] {
            assert!(clear(crate::AntiEntropyObservation { server_pts: head, ..row.clone() }).is_empty());
        }
        assert!(clear(crate::AntiEntropyObservation { key: (3901, 1), ..row.clone() }).is_empty());
        assert!(clear(crate::AntiEntropyObservation { local_pts: 1, ..row.clone() }).is_empty());
        assert_eq!(store.get_channel_unread_count(uid, 3901, 2).unwrap(), 3);
        let page = store.read_local_channels(uid, vec![(3901, 1), (3901, 2)], 0).unwrap();
        assert_eq!((page[0].state.unread, page[1].state.unread), (0, 3));
        assert_eq!(clear(row.clone()), vec![(3901, 2)]);
        assert!(clear(row).is_empty());
        assert_eq!(store.get_channel_unread_count(uid, 3901, 2).unwrap(), 0);
        assert_eq!(store.list_channels(uid, 20, 0).unwrap()[0].unread_count, 0);
    }

    #[test]
    fn channel_reads_self_heal_stale_unread_when_materialized_projection_is_zero() {
        let store = test_store();
        let uid = "10011";
        let uid_num = uid.parse::<u64>().expect("uid parse");
        let channel_id = 9301;
        let channel_type = 1;

        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id,
                    channel_type,
                    channel_name: "dm-9301".to_string(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 1,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 1_700_000_000_020,
                    last_local_message_id: 0,
                    last_msg_content: "self-message".to_string(),
                    version: 3001,
                    peer_user_id: None,
                },
            )
            .expect("upsert stale unread channel");
        store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 89301,
                    local_message_id: 0,
                    channel_id,
                    channel_type,
                    timestamp: 1_700_000_000_020,
                    from_uid: uid_num,
                    message_type: 1,
                    content: "{\"content\":\"self-message\"}".to_string(),
                    status: 2,
                    pts: 20,
                    order_seq: 20,
                    searchable_word: "self-message".to_string(),
                    setting: 0,
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("insert self message");
        store
            .upsert_channel_extra(
                uid,
                &UpsertChannelExtraInput {
                    channel_id,
                    channel_type,
                    browse_to: 20,
                    keep_pts: 20,
                    keep_offset_y: 0,
                    draft: String::new(),
                    draft_updated_at: 0,
                },
            )
            .expect("seed keep pts");

        let row = store
            .get_channel_by_id(uid, channel_id)
            .expect("get channel after self-heal")
            .expect("channel exists");
        assert_eq!(row.unread_count, 0);

        let page = store.list_channels(uid, 20, 0).expect("list channels");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].unread_count, 0);

        let persisted = store
            .get_channel_by_id(uid, channel_id)
            .expect("get persisted channel")
            .expect("channel exists");
        assert_eq!(persisted.unread_count, 0);
        assert!(store.covered_zero(uid, channel_id, channel_type).unwrap());
        assert!(!store.covered_zero(uid, channel_id, 2).unwrap());
        store.conn_for_user(uid).unwrap()
            .execute("UPDATE channel_extra SET keep_pts=0 WHERE channel_id=9301", []).unwrap();
        assert!(!store.covered_zero(uid, channel_id, channel_type).unwrap());
    }

    #[test]
    fn channel_preview_falls_back_to_synced_fields_without_local_messages() {
        let store = test_store();
        let uid = "10009";
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 9201,
                    channel_type: 2,
                    channel_name: "group-9201".to_string(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 0,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 555666777,
                    last_local_message_id: 0,
                    last_msg_content: "synced-preview".to_string(),
                    version: 2001,
                    peer_user_id: None,
                },
            )
            .expect("upsert synced preview channel");

        let row = store
            .get_channel_by_id(uid, 9201)
            .expect("get channel")
            .expect("channel exists");
        assert_eq!(row.last_msg_timestamp, 555666777);
        assert_eq!(row.last_msg_content, "synced-preview");
        assert_eq!(row.last_local_message_id, 0);

        let page = store.list_channels(uid, 20, 0).expect("list channels");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].last_msg_timestamp, 555666777);
        assert_eq!(page[0].last_msg_content, "synced-preview");
        assert_eq!(page[0].last_local_message_id, 0);
    }

    #[test]
    fn local_message_materialization_overrides_synced_channel_preview() {
        let store = test_store();
        let uid = "10010";
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 9202,
                    channel_type: 2,
                    channel_name: "group-9202".to_string(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 0,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 111,
                    last_local_message_id: 0,
                    last_msg_content: "stale-synced-preview".to_string(),
                    version: 2002,
                    peer_user_id: None,
                },
            )
            .expect("upsert initial channel");

        let inserted = store
            .upsert_remote_message_with_result(
                uid,
                &UpsertRemoteMessageInput {
                    server_message_id: 88001,
                    local_message_id: 0,
                    channel_id: 9202,
                    channel_type: 2,
                    timestamp: 999888777,
                    from_uid: 10086,
                    message_type: 1,
                    content: "{\"content\":\"fresh-local-message\"}".to_string(),
                    status: 2,
                    pts: 12,
                    setting: 0,
                    order_seq: 12,
                    searchable_word: "fresh local message".to_string(),
                    extra: "{}".to_string(),
                    timestamp_precision: crate::canonical_inbound::TimePrecision::Milliseconds,
                    mime_type: None,
                    revoked: false,
                },
            )
            .expect("insert local materialized message");
        let latest = store
            .list_messages(uid, 9202, 2, 10, 0)
            .expect("list messages");
        assert_eq!(latest.len(), 1);

        let row = store
            .get_channel_by_id(uid, 9202)
            .expect("get channel")
            .expect("channel exists");
        assert_eq!(row.last_msg_timestamp, latest[0].created_at);
        assert_eq!(
            row.last_msg_content,
            "{\"content\":\"fresh-local-message\"}"
        );
        assert_eq!(row.last_local_message_id, inserted.message_id);

        let page = store.list_channels(uid, 20, 0).expect("list channels");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].last_msg_timestamp, latest[0].created_at);
        assert_eq!(
            page[0].last_msg_content,
            "{\"content\":\"fresh-local-message\"}"
        );
        assert_eq!(page[0].last_local_message_id, inserted.message_id);
    }

    #[test]
    fn upsert_and_get_channel_extra() {
        let store = test_store();
        let uid = "10008";
        store
            .upsert_channel_extra(
                uid,
                &UpsertChannelExtraInput {
                    channel_id: 9100,
                    channel_type: 1,
                    browse_to: 123,
                    keep_pts: 456,
                    keep_offset_y: 20,
                    draft: "hello draft".to_string(),
                    draft_updated_at: 9999,
                },
            )
            .expect("upsert channel_extra");

        let row = store
            .get_channel_extra(uid, 9100, 1)
            .expect("get channel_extra")
            .expect("channel_extra exists");
        assert_eq!(row.channel_id, 9100);
        assert_eq!(row.browse_to, 123);
        assert_eq!(row.keep_pts, 456);
        assert_eq!(row.keep_offset_y, 20);
        assert_eq!(row.draft, "hello draft");
        assert_eq!(row.draft_updated_at, 9999);
    }

    #[test]
    fn member_batch_preserves_order_versions_and_rolls_back_as_a_unit() {
        use super::MemberChange::{Delete, Upsert};
        let store = test_store();
        let uid = "10101";
        let row = |user_id, version| Upsert(UpsertGroupMemberInput {
            group_id: 12, user_id, version, updated_at: version, role: 0, status: 0,
            alias: None, is_muted: false, joined_at: 1,
        });
        let members = || store.list_group_members(uid, 12, 100, 0).unwrap()
            .into_iter().map(|m| (m.user_id, m.version)).collect::<Vec<_>>();
        store.apply_member_batch(uid, &[row(1, 4), row(1, 2), row(2, 8), Delete(12, 2), row(2, 5)]).unwrap();
        assert_eq!(members(), [(2, 5), (1, 4)]);
        store.conn_for_user(uid).unwrap().execute_batch(
            "CREATE TEMP TRIGGER reject_member BEFORE INSERT ON group_member
             WHEN NEW.user_id=3 BEGIN SELECT RAISE(ABORT,'injected'); END;"
        ).unwrap();
        assert!(store.apply_member_batch(uid, &[Delete(12, 2), row(1, 9), row(3, 1)]).is_err());
        assert_eq!(members(), [(2, 5), (1, 4)]);
        let oversized: Vec<_> = (0..=super::MEMBER_BATCH_LIMIT).map(|_| Delete(12, 1)).collect();
        assert!(store.apply_member_batch(uid, &oversized).is_err());
        assert_eq!(members(), [(2, 5), (1, 4)]);
    }

    #[test]
    fn upsert_and_list_user_friend_group_entities() {
        let store = test_store();
        let uid = "10009";

        store
            .upsert_user(
                uid,
                &crate::UpsertUserInput {
                    user_id: 20001,
                    username: Some("alice".to_string()),
                    nickname: Some("Alice".to_string()),
                    alias: Some("A".to_string()),
                    avatar: Some("avatar://alice".to_string()),
                    user_type: 0,
                    is_deleted: false,
                    channel_id: "c-alice".to_string(),
                    version: 1000,
                    updated_at: 1000,
                },
            )
            .expect("upsert user");
        let user = store
            .get_user_by_id(uid, 20001)
            .expect("get user")
            .expect("user exists");
        assert_eq!(user.username.as_deref(), Some("alice"));
        assert_eq!(user.version, 1000);
        store
            .upsert_user(
                uid,
                &crate::UpsertUserInput {
                    user_id: 20001,
                    username: Some("stale-alice".to_string()),
                    nickname: Some("Stale Alice".to_string()),
                    alias: Some("stale".to_string()),
                    avatar: Some("avatar://stale".to_string()),
                    user_type: 9,
                    is_deleted: true,
                    channel_id: "stale-channel".to_string(),
                    version: 999,
                    updated_at: 999,
                },
            )
            .expect("upsert stale user");
        let user = store
            .get_user_by_id(uid, 20001)
            .expect("get user after stale upsert")
            .expect("user exists after stale upsert");
        assert_eq!(user.username.as_deref(), Some("alice"));
        assert_eq!(user.nickname.as_deref(), Some("Alice"));
        assert_eq!(user.alias.as_deref(), Some("A"));
        assert_eq!(user.version, 1000);

        store
            .upsert_friend(
                uid,
                &crate::UpsertFriendInput {
                    user_id: 20001,
                    tags: Some("work".to_string()),
                    is_pinned: true,
                    created_at: 1000,
                    version: 1001,
                    updated_at: 1001,
                    status: 1,
                    is_outgoing: None,
                    request_message: None,
                    request_source: None,
                    request_source_id: None,
                },
            )
            .expect("upsert friend");
        let friends = store.list_friends(uid, 20, 0).expect("list friends");
        assert_eq!(friends.len(), 1);
        assert_eq!(friends[0].user_id, 20001);
        assert!(friends[0].is_pinned);
        assert_eq!(friends[0].version, 1001);
        store
            .upsert_friend(
                uid,
                &crate::UpsertFriendInput {
                    user_id: 20001,
                    tags: Some("stale".to_string()),
                    is_pinned: false,
                    created_at: 999,
                    version: 1000,
                    updated_at: 1000,
                    status: 1,
                    is_outgoing: None,
                    request_message: None,
                    request_source: None,
                    request_source_id: None,
                },
            )
            .expect("upsert stale friend");
        let friends = store
            .list_friends(uid, 20, 0)
            .expect("list friends after stale upsert");
        assert_eq!(friends.len(), 1);
        assert_eq!(friends[0].tags.as_deref(), Some("work"));
        assert!(friends[0].is_pinned);
        assert_eq!(friends[0].version, 1001);
        store.delete_friend(uid, 20001).expect("delete friend");
        let friends = store
            .list_friends(uid, 20, 0)
            .expect("list friends after delete");
        assert!(friends.is_empty());
        store
            .upsert_blacklist_entry(
                uid,
                &crate::UpsertBlacklistInput {
                    blocked_user_id: 20001,
                    created_at: 1003,
                    updated_at: 1004,
                },
            )
            .expect("upsert blacklist entry");
        let blacklist = store
            .list_blacklist_entries(uid, 20, 0)
            .expect("list blacklist entries");
        assert_eq!(blacklist.len(), 1);
        assert_eq!(blacklist[0].blocked_user_id, 20001);
        store
            .delete_blacklist_entry(uid, 20001)
            .expect("delete blacklist entry");
        let blacklist = store
            .list_blacklist_entries(uid, 20, 0)
            .expect("list blacklist entries after delete");
        assert!(blacklist.is_empty());

        store
            .upsert_group(
                uid,
                &crate::UpsertGroupInput {
                    group_id: 30001,
                    name: Some("group-a".to_string()),
                    avatar: "avatar://group-a".to_string(),
                    owner_id: Some(20001),
                    is_dismissed: false,
                    member_count: None,
                    created_at: 1000,
                    version: 1002,
                    updated_at: 1002,
                },
            )
            .expect("upsert group");
        let group = store
            .get_group_by_id(uid, 30001)
            .expect("get group")
            .expect("group exists");
        assert_eq!(group.name.as_deref(), Some("group-a"));
        assert_eq!(group.version, 1002);
        store
            .upsert_group(
                uid,
                &crate::UpsertGroupInput {
                    group_id: 30001,
                    name: Some("stale-group".to_string()),
                    avatar: "avatar://stale-group".to_string(),
                    owner_id: Some(99999),
                    is_dismissed: true,
                    member_count: None,
                    created_at: 999,
                    version: 1001,
                    updated_at: 1001,
                },
            )
            .expect("upsert stale group");
        let group = store
            .get_group_by_id(uid, 30001)
            .expect("get group after stale upsert")
            .expect("group exists after stale upsert");
        assert_eq!(group.name.as_deref(), Some("group-a"));
        assert_eq!(group.owner_id, Some(20001));
        assert!(!group.is_dismissed);
        assert_eq!(group.version, 1002);

        store
            .upsert_group_member(
                uid,
                &crate::UpsertGroupMemberInput {
                    group_id: 30001,
                    user_id: 20001,
                    role: 0,
                    status: 0,
                    alias: Some("owner".to_string()),
                    is_muted: false,
                    joined_at: 1003,
                    version: 1004,
                    updated_at: 1004,
                },
            )
            .expect("upsert group member");
        let members = store
            .list_group_members(uid, 30001, 20, 0)
            .expect("list group members");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].user_id, 20001);
        assert_eq!(members[0].display_name, "owner");
        // delete_friend above removed this friend-only field; the public group
        // projection must not resurrect or expose it.
        assert_eq!(members[0].username, None);
        assert_eq!(members[0].nickname.as_deref(), Some("Alice"));
        assert_eq!(members[0].user_alias.as_deref(), Some("A"));
        assert_eq!(members[0].avatar, "avatar://alice");
        assert_eq!(members[0].version, 1004);
        store
            .upsert_group_member(
                uid,
                &crate::UpsertGroupMemberInput {
                    group_id: 30001,
                    user_id: 20001,
                    role: 2,
                    status: 9,
                    alias: Some("stale".to_string()),
                    is_muted: true,
                    joined_at: 1002,
                    version: 1003,
                    updated_at: 1003,
                },
            )
            .expect("upsert stale group member");
        let members = store
            .list_group_members(uid, 30001, 20, 0)
            .expect("list group members after stale upsert");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].role, 0);
        assert_eq!(members[0].status, 0);
        assert_eq!(members[0].alias.as_deref(), Some("owner"));
        assert_eq!(members[0].display_name, "owner");
        assert!(!members[0].is_muted);
        assert_eq!(members[0].version, 1004);

        // The view is a live JOIN, not denormalized member data. A profile
        // update changes the projected name without rewriting group_member.
        store
            .upsert_user(
                uid,
                &crate::UpsertUserInput {
                    user_id: 20001,
                    username: Some("alice-2".to_string()),
                    nickname: Some("Alice 2".to_string()),
                    alias: Some("A2".to_string()),
                    avatar: Some("avatar://alice-2".to_string()),
                    user_type: 0,
                    is_deleted: false,
                    channel_id: "c-alice".to_string(),
                    version: 2000,
                    updated_at: 2000,
                },
            )
            .expect("update user projection");
        let members = store
            .list_group_members(uid, 30001, 20, 0)
            .expect("list group members after user update");
        assert_eq!(members[0].display_name, "owner");
        assert_eq!(members[0].nickname.as_deref(), Some("Alice 2"));
        assert_eq!(members[0].avatar, "avatar://alice-2");
        store
            .delete_group_member(uid, 30001, 20001)
            .expect("delete group member");
        let members = store
            .list_group_members(uid, 30001, 20, 0)
            .expect("list group members after delete");
        assert!(members.is_empty());

        store
            .upsert_channel_member(
                uid,
                &crate::UpsertChannelMemberInput {
                    channel_id: 30001,
                    channel_type: 2,
                    member_uid: 20001,
                    member_name: "alice".to_string(),
                    member_remark: "owner".to_string(),
                    member_avatar: "avatar://alice".to_string(),
                    member_invite_uid: 20001,
                    role: 1,
                    status: 1,
                    is_deleted: false,
                    robot: 0,
                    version: 1,
                    created_at: 1005,
                    updated_at: 1006,
                    extra: "{}".to_string(),
                    forbidden_expiration_time: 0,
                    member_avatar_cache_key: "cache-alice".to_string(),
                },
            )
            .expect("upsert channel member");
        let ch_members = store
            .list_channel_members(uid, 30001, 2, 20, 0)
            .expect("list channel members");
        assert_eq!(ch_members.len(), 1);
        assert_eq!(ch_members[0].member_uid, 20001);
        store
            .delete_channel_member(uid, 30001, 2, 20001)
            .expect("delete channel member");
        let ch_members_after = store
            .list_channel_members(uid, 30001, 2, 20, 0)
            .expect("list channel members after delete");
        assert!(ch_members_after.is_empty());
    }

    #[test]
    fn batch_upsert_users_materializes_a_large_identity_page_in_one_call() {
        let store = test_store();
        let uid = "batch-users";
        let inputs: Vec<_> = (1..=1_000)
            .map(|user_id| crate::UpsertUserInput {
                user_id,
                username: Some(format!("user-{user_id}")),
                nickname: Some(format!("User {user_id}")),
                alias: None,
                avatar: Some(String::new()),
                user_type: 0,
                is_deleted: false,
                channel_id: String::new(),
                version: user_id as i64,
                updated_at: user_id as i64,
            })
            .collect();

        store
            .batch_upsert_users(uid, &inputs)
            .expect("batch upsert users");

        let first = store
            .get_user_by_id(uid, 1)
            .expect("read first")
            .expect("first exists");
        let last = store
            .get_user_by_id(uid, 1_000)
            .expect("read last")
            .expect("last exists");
        assert_eq!(first.nickname.as_deref(), Some("User 1"));
        assert_eq!(last.nickname.as_deref(), Some("User 1000"));
    }

    #[test]
    fn reaction_mention_reminder_lifecycle() {
        let store = test_store();
        let uid = "10010";

        store
            .upsert_message_reaction(
                uid,
                &crate::UpsertMessageReactionInput {
                    channel_id: 500,
                    channel_type: 1,
                    uid: 20001,
                    name: "alice".to_string(),
                    emoji: "👍".to_string(),
                    message_id: 70001,
                    seq: 1,
                    is_deleted: false,
                    created_at: 12345,
                },
            )
            .expect("upsert reaction");
        let reactions = store
            .list_message_reactions(uid, 70001, 20, 0)
            .expect("list reactions");
        assert_eq!(reactions.len(), 1);
        assert_eq!(reactions[0].emoji, "👍");

        let mention_id = store
            .record_mention(
                uid,
                &crate::MentionInput {
                    message_id: 70001,
                    channel_id: 500,
                    channel_type: 1,
                    mentioned_user_id: 20001,
                    sender_id: 20002,
                    is_mention_all: false,
                    created_at: 20000,
                },
            )
            .expect("record mention");
        assert!(mention_id > 0);
        let unread = store
            .get_unread_mention_count(uid, 500, 1, 20001)
            .expect("get unread mention");
        assert_eq!(unread, 1);
        let ids = store
            .list_unread_mention_message_ids(uid, 500, 1, 20001, 10)
            .expect("list unread mention ids");
        assert_eq!(ids, vec![70001]);
        store
            .mark_mention_read(uid, 70001, 20001)
            .expect("mark mention read");
        let unread_after = store
            .get_unread_mention_count(uid, 500, 1, 20001)
            .expect("get unread mention after");
        assert_eq!(unread_after, 0);

        store
            .upsert_reminder(
                uid,
                &crate::UpsertReminderInput {
                    reminder_id: 80001,
                    message_id: 70001,
                    pts: 100,
                    channel_id: 500,
                    channel_type: 1,
                    uid: 20001,
                    reminder_type: 1,
                    text: "todo".to_string(),
                    data: "{}".to_string(),
                    is_locate: false,
                    version: 1,
                    done: false,
                    need_upload: true,
                    publisher: Some(20002),
                },
            )
            .expect("upsert reminder");
        let reminders = store
            .list_pending_reminders(uid, 20001, 20, 0)
            .expect("list pending reminders");
        assert_eq!(reminders.len(), 1);
        assert_eq!(reminders[0].reminder_id, 80001);
        store
            .mark_reminder_done(uid, 80001, true)
            .expect("mark reminder done");
        let reminders_after = store
            .list_pending_reminders(uid, 20001, 20, 0)
            .expect("list pending reminders after");
        assert!(reminders_after.is_empty());
    }

    #[test]
    fn update_local_message_id_and_status() {
        let store = test_store();
        let uid = "10004";
        let input = NewMessage {
            channel_id: 10,
            channel_type: 1,
            from_uid: 20,
            message_type: 1,
            content: "local-id".to_string(),
            searchable_word: "local-id".to_string(),
            setting: 0,
            extra: "{}".to_string(),
            mime_type: None,
            media_downloaded: false,
            thumb_status: 0,
        };
        let message_id = store
            .create_local_message(uid, &input, 0)
            .expect("create local message");

        store
            .update_local_message_id(uid, message_id, 1234567890)
            .expect("update local_message_id");
        store
            .update_message_status(uid, message_id, 2)
            .expect("update status");

        let conn = store.conn_for_user(uid).expect("open conn");
        let row: (i64, i32) = conn
            .query_row(
                "SELECT local_message_id, status FROM message WHERE id = ?1",
                params![message_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("query message");
        assert_eq!(row.0 as u64, 1234567890);
        assert_eq!(row.1, 2);
    }

    #[test]
    fn mark_message_delivered_returns_local_message_id_once() {
        let store = test_store();
        let uid = "10004-delivery";
        let input = NewMessage {
            channel_id: 10,
            channel_type: 1,
            from_uid: 20,
            message_type: 1,
            content: "delivery".to_string(),
            searchable_word: "delivery".to_string(),
            setting: 0,
            extra: "{}".to_string(),
            mime_type: None,
            media_downloaded: false,
            thumb_status: 0,
        };
        let message_id = store
            .create_local_message(uid, &input, 0)
            .expect("create local message");
        store
            .mark_message_sent(uid, message_id, 9_001, 1)
            .expect("assign server message id");

        assert!(store.mark_delivery_batch(uid, &[]).is_err());
        assert!(store.mark_delivery_batch(uid, &[(9_001,1);crate::timeline_batch::LIMIT+1]).is_err());
        store.conn_for_user(uid).unwrap().execute_batch(
            "CREATE TEMP TRIGGER fail_delivery BEFORE INSERT ON message_extra
             WHEN NEW.delivered_at=777 BEGIN SELECT RAISE(ABORT,'forced rollback'); END;"
        ).unwrap();
        assert!(store.mark_delivery_batch(uid,&[(9_001,222),(9_001,777)]).is_err());
        // The rolled-back first row must not suppress the next real event.
        assert_eq!(
            store
                .mark_message_delivered(uid, 9_001, 123)
                .expect("mark delivered"),
            Some(message_id),
        );
        assert_eq!(
            store
                .mark_message_delivered(uid, 9_001, 456)
                .expect("ignore duplicate receipt"),
            None,
        );
        assert_eq!(
            store
                .mark_message_delivered(uid, 99_999, 456)
                .expect("ignore unknown receipt"),
            None,
        );
        assert!(
            store
                .get_message_by_id(uid, message_id)
                .expect("read message")
                .expect("message exists")
                .delivered
        );
    }

    #[test]
    fn message_extra_revoke_edit_pin_lifecycle() {
        let store = test_store();
        let uid = "10011";
        let input = NewMessage {
            channel_id: 777,
            channel_type: 1,
            from_uid: 200,
            message_type: 1,
            content: "before-edit".to_string(),
            searchable_word: "before-edit".to_string(),
            setting: 0,
            extra: "{}".to_string(),
            mime_type: None,
            media_downloaded: false,
            thumb_status: 0,
        };
        let message_id = store
            .create_local_message(uid, &input, 0)
            .expect("create message");

        store
            .set_message_revoke(uid, message_id, true, Some(30001))
            .expect("set revoke");
        let revoked_row = store
            .get_message_by_id(uid, message_id)
            .expect("get revoked message")
            .expect("message exists");
        assert_eq!(revoked_row.message_type, 0);
        assert_eq!(revoked_row.content, "消息已撤回");
        assert!(revoked_row.revoked);
        assert_eq!(revoked_row.revoked_by, Some(30001));
        store
            .edit_message(uid, message_id, "after-edit", 123)
            .expect("edit message");
        store
            .set_message_pinned(uid, message_id, true)
            .expect("set pinned");

        let row = store
            .get_message_by_id(uid, message_id)
            .expect("get message")
            .expect("message exists");
        assert_eq!(row.content, "after-edit");

        let extra = store
            .get_message_extra(uid, message_id)
            .expect("get message extra")
            .expect("message extra exists");
        assert!(extra.revoke);
        assert_eq!(extra.revoker, Some(30001));
        assert_eq!(extra.content_edit.as_deref(), Some("after-edit"));
        assert_eq!(extra.edited_at, 123);
        assert!(extra.is_pinned);
    }

    /// 空名群（group.name 为 NULL、无成员行）：标题返回**空串**，由 UI 渲染
    /// 本地化的「群聊」。
    ///
    /// 原来这里兜底 `CAST(channel_id AS TEXT)`，于是刚被拉进的群在 group 实体
    /// 到达前显示成一串数字——与「绝不显示裸 id」的规则冲突，只是 DM 那边守住了、
    /// 群这边漏了。裸 id 不是名字，占位文案也不能落进 SDK（切语言就成了硬编码），
    /// 所以 SDK 给空、UI 给 typed 文案。
    ///
    /// 群**不套发布屏障**：typed「群聊」是合理占位，藏掉整个群反而让用户没有入口。
    #[test]
    fn empty_name_group_yields_no_title_and_lets_the_ui_localize_it() {
        let store = test_store();
        let uid = "10099";
        store
            .upsert_group(
                uid,
                &UpsertGroupInput {
                    group_id: 9_900_000_001,
                    name: None,
                    avatar: String::new(),
                    owner_id: Some(1),
                    is_dismissed: false,
                    member_count: None,
                    created_at: 1,
                    version: 1,
                    updated_at: 1,
                },
            )
            .expect("upsert group");
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 9_900_000_001,
                    channel_type: 2,
                    channel_name: String::new(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 0,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 1,
                    last_local_message_id: 0,
                    last_msg_content: String::new(),
                    version: 1,
                    peer_user_id: None,
                },
            )
            .expect("upsert channel");

        let rows = store.list_channels(uid, 20, 0).expect("list channels");
        let row = rows
            .iter()
            .find(|c| c.channel_id == 9_900_000_001)
            .expect("synthetic group row present");
        assert_eq!(
            row.channel_name, "",
            "标题留空由 UI 渲染本地化的「群聊」，不能是裸 channel_id"
        );

        // 两个查询必须同口径，否则实时路径和冷启动会显示不同的标题。
        let single = store
            .get_channel_by_id(uid, 9_900_000_001)
            .expect("get channel")
            .expect("channel exists");
        assert_eq!(single.channel_name, "");
    }

    /// 群名由成员拼接兜底时，**缺资料的成员跳过**而不是拿 uid 充数。
    /// 一个陌生成员没同步到，不该让整个群标题里混进一串数字。
    #[test]
    fn group_name_from_members_skips_members_without_a_profile() {
        let store = test_store();
        let uid = "10107";
        store.ensure_user_storage(uid).expect("ensure storage");
        let group_id: u64 = 9_900_000_777;

        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: group_id,
                    channel_type: 2,
                    channel_name: String::new(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 0,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 10,
                    last_local_message_id: 0,
                    last_msg_content: String::new(),
                    version: 1,
                    peer_user_id: None,
                },
            )
            .expect("upsert group channel");

        for (member, named) in [(8001u64, true), (8002u64, false)] {
            if named {
                store
                    .upsert_user(
                        uid,
                        &UpsertUserInput {
                            user_id: member,
                            username: Some("alice".to_string()),
                            nickname: Some("Alice".to_string()),
                            alias: None,
                            avatar: Some(String::new()),
                            user_type: 0,
                            is_deleted: false,
                            channel_id: String::new(),
                            version: 1,
                            updated_at: 1,
                        },
                    )
                    .expect("upsert member user");
            }
            store
                .upsert_group_member(
                    uid,
                    &UpsertGroupMemberInput {
                        group_id,
                        user_id: member,
                        role: 2,
                        status: 0,
                        alias: None,
                        is_muted: false,
                        joined_at: 1,
                        version: 1,
                        updated_at: 1,
                    },
                )
                .expect("upsert group member");
        }

        let rows = store.list_channels(uid, 20, 0).expect("list channels");
        let row = rows
            .iter()
            .find(|c| c.channel_id == group_id)
            .expect("group row present");
        assert_eq!(
            row.channel_name, "Alice",
            "缺资料的成员应被跳过，而不是把 8002 拼进群名"
        );
        assert!(!row.channel_name.contains("8002"));
    }

    /// 生产回归（2026-09-09）：绑邀请码时对端还没设昵称，几十秒后设了，
    /// 而好友这边的会话标题永远停在用户名。
    ///
    /// 客户端这一半的成因是**版本号跨实体比较**：`user.version` 是所有资料写入的闸门，
    /// 但当时 friend 分支往里写的是好友关系的 sync_version、channel_member 分支写的是
    /// 它自己的 sync_version——三个互不相干的数列。谁碰巧号大谁就永久赢。
    ///
    /// 修复后 friend 内嵌资料带的是 user 自己的版本，channel_member 不再声称版本(0)。
    #[test]
    fn a_partial_writer_cannot_outrank_the_user_entity_with_a_foreign_version() {
        let store = test_store();
        let uid = "10131";
        store.ensure_user_storage(uid).expect("ensure storage");

        // 权威 user 实体先到：昵称是用户刚设好的那个。
        store
            .upsert_user(
                uid,
                &UpsertUserInput {
                    user_id: 36,
                    username: None, // D5：别人的 username 不由 user 实体下发
                    nickname: Some("IOS17Pro".to_string()),
                    alias: None,
                    avatar: Some(String::new()),
                    user_type: 0,
                    is_deleted: false,
                    channel_id: String::new(),
                    version: 55,
                    updated_at: 55,
                },
            )
            .expect("user entity");

        // 只知道账号名的写入方随后到达，并且**带着一个更大的外来版本号**——这正是
        // 修复前的真实形态：好友关系/频道成员的 sync_version 来自另一条数列，凑巧
        // 比 user 的大，于是它顺利通过版本闸，把刚到的昵称抹成空。
        store
            .upsert_user(
                uid,
                &UpsertUserInput {
                    user_id: 36,
                    username: Some("ios013739a".to_string()),
                    nickname: None,
                    alias: None,
                    avatar: Some(String::new()),
                    user_type: 0,
                    is_deleted: false,
                    channel_id: String::new(),
                    version: 99,
                    updated_at: 99,
                },
            )
            .expect("partial write");

        let user = store
            .list_users_by_ids(uid, &[36])
            .expect("read back")
            .into_iter()
            .next()
            .expect("user row");
        assert_eq!(
            user.username.as_deref(),
            Some("ios013739a"),
            "the partial write still contributes the field it does know",
        );
        assert_eq!(
            user.nickname.as_deref(),
            Some("IOS17Pro"),
            "a partial write must not erase the authoritative nickname, whatever version it claims",
        );
    }

    /// 顺序验收：**权威 55 → 无版本部分写入 → 权威 56**，最终必须是 56 的昵称。
    ///
    /// 只验证「部分写入没有立刻抹掉昵称」是不够的：如果它顺手把 `user.version` 抬高，
    /// 后续每一次正常的实体同步都会被闸门挡住，这个用户的资料从此冻结。所以断言分
    /// 两层——内容对，且**版本没有被无关来源抬高**。
    #[test]
    fn a_versionless_write_neither_overwrites_nor_raises_the_version() {
        let store = test_store();
        let uid = "10133";
        store.ensure_user_storage(uid).expect("ensure storage");

        let write = |nickname: Option<&str>, username: Option<&str>, version: i64| {
            store
                .upsert_user(
                    uid,
                    &UpsertUserInput {
                        user_id: 77,
                        username: username.map(|s| s.to_string()),
                        nickname: nickname.map(|s| s.to_string()),
                        alias: None,
                        avatar: None,
                        user_type: 0,
                        is_deleted: false,
                        channel_id: String::new(),
                        version,
                        updated_at: version,
                    },
                )
                .expect("upsert")
        };
        let row = || {
            store
                .list_users_by_ids(uid, &[77])
                .expect("read back")
                .into_iter()
                .next()
                .expect("user row")
        };

        write(Some("v55"), None, 55);
        assert_eq!(row().nickname.as_deref(), Some("v55"));

        // 无版本的部分写入：只补它知道的空缺(username),不碰已有昵称,不碰版本。
        write(Some("stale"), Some("acct"), 0);
        assert_eq!(
            row().nickname.as_deref(),
            Some("v55"),
            "无版本写入不得覆盖已确认资料"
        );
        assert_eq!(
            row().username.as_deref(),
            Some("acct"),
            "但它该补上本地缺的字段"
        );

        // 下一版权威资料必须能落地——如果刚才那次把版本抬高了,这里就会被挡住。
        write(Some("v56"), None, 56);
        assert_eq!(
            row().nickname.as_deref(),
            Some("v56"),
            "a versionless write must not lock out the next authoritative update",
        );
    }

    /// 晚到的旧详情响应不得盖掉已经同步到的新资料。
    ///
    /// 竞态：详情请求先读到旧昵称 → 响应在路上；实体增量先落库了新昵称；旧响应才到。
    /// 只要详情响应带着它那次读取的 `sync_version`，版本闸就能正确拒掉它。这也是为什么
    /// 详情必须带版本——不带版本的写入即使内容是旧的也会被当成"补空缺"放行。
    #[test]
    fn a_late_stale_detail_response_loses_to_the_newer_entity_row() {
        let store = test_store();
        let uid = "10135";
        store.ensure_user_storage(uid).expect("ensure storage");

        let write = |nickname: &str, version: i64| {
            store
                .upsert_user(
                    uid,
                    &UpsertUserInput {
                        user_id: 88,
                        username: Some("acct".to_string()),
                        nickname: Some(nickname.to_string()),
                        alias: None,
                        avatar: None,
                        user_type: 0,
                        is_deleted: false,
                        channel_id: String::new(),
                        version,
                        updated_at: version,
                    },
                )
                .expect("upsert")
        };
        let nickname_now = || {
            store
                .list_users_by_ids(uid, &[88])
                .expect("read back")
                .into_iter()
                .next()
                .expect("user row")
                .nickname
        };

        write("A", 60); // 详情请求读到的那一版
        write("B", 61); // 实体增量先落库
        assert_eq!(nickname_now().as_deref(), Some("B"));

        write("A", 60); // 旧详情响应姗姗来迟
        assert_eq!(
            nickname_now().as_deref(),
            Some("B"),
            "a stale detail response must not overwrite a newer entity row",
        );
    }

    /// 权威清除 → 无版本旧资料晚到 → **仍然保持清除**。
    ///
    /// 「本地是空的就可以填」是错的判据：权威写下的空值也是一个值。头像被 v61 清掉后，
    /// 一条带着上周头像 URL 的频道成员行如果把它填回去，本地就变成「v61 的版本号 +
    /// 复活的内容」——而 61 已被记为见过，之后任何同步都纠不回来。昵称同理。
    ///
    /// 归属规则（ENTITY_INVALIDATION_SYNC_SPEC §4.2）：nickname/avatar 归 user 实体，
    /// 本地一旦有权威快照就不许无版本写入碰；username 归 friend 实体，缺就能补。
    #[test]
    fn a_versionless_write_cannot_resurrect_an_authoritative_clear() {
        let store = test_store();
        let uid = "10137";
        store.ensure_user_storage(uid).expect("ensure storage");

        let put =
            |nickname: Option<&str>, avatar: Option<&str>, username: Option<&str>, version: i64| {
                store
                    .upsert_user(
                        uid,
                        &UpsertUserInput {
                            user_id: 55,
                            username: username.map(|s| s.to_string()),
                            nickname: nickname.map(|s| s.to_string()),
                            alias: None,
                            avatar: avatar.map(|s| s.to_string()),
                            user_type: 0,
                            is_deleted: false,
                            channel_id: String::new(),
                            version,
                            updated_at: version,
                        },
                    )
                    .expect("upsert")
            };
        let row = || {
            store
                .list_users_by_ids(uid, &[55])
                .expect("read back")
                .into_iter()
                .next()
                .expect("user row")
        };

        // 权威快照：有昵称有头像。
        put(Some("Named"), Some("https://cdn/a.png"), None, 60);
        assert_eq!(row().avatar, "https://cdn/a.png");

        // 权威清除：这个人删掉了头像，也清空了昵称。
        put(Some(""), Some(""), None, 61);
        assert_eq!(row().nickname.as_deref(), Some(""));
        assert_eq!(row().avatar, "");

        // 一条无版本的旧资料晚到（频道成员行仍带着上周的值）。
        put(Some("Named"), Some("https://cdn/a.png"), Some("acct"), 0);
        assert_eq!(
            row().avatar,
            "",
            "a versionless write must not resurrect a cleared avatar",
        );
        assert_eq!(
            row().nickname.as_deref(),
            Some(""),
            "a versionless write must not resurrect a cleared nickname",
        );
        // 但它仍可以补自己拥有的、本地确实缺的字段。
        assert_eq!(row().username.as_deref(), Some("acct"));
    }

    /// 权威清除头像时，缓存引用必须一起归零。
    ///
    /// `avatar_local_path` 是 AVATAR_CACHE_SPEC §4 定义的 **UI 唯一头像来源**。只把
    /// `avatar` 清成空串、留着本地路径，等于删了头像还继续显示上周下载的那张图，
    /// 而且重启也不会好——脏数据在本地库里。
    #[test]
    fn clearing_an_avatar_also_drops_the_cached_file_reference() {
        let store = test_store();
        let uid = "10138";
        store.ensure_user_storage(uid).expect("ensure storage");

        let put = |avatar: Option<&str>, version: i64| {
            store
                .upsert_user(
                    uid,
                    &UpsertUserInput {
                        user_id: 66,
                        username: Some("acct".to_string()),
                        nickname: Some("Named".to_string()),
                        alias: None,
                        avatar: avatar.map(|s| s.to_string()),
                        user_type: 0,
                        is_deleted: false,
                        channel_id: String::new(),
                        version,
                        updated_at: version,
                    },
                )
                .expect("upsert")
        };

        put(Some("https://cdn/a.png"), 70);
        store
            .set_user_avatar_cache(uid, 66, "https://cdn/a.png", "/tmp/a.img")
            .expect("cache the download");
        let cached = store
            .get_user_avatar_cache(uid, 66)
            .expect("read cache")
            .expect("cache row");
        assert_eq!(
            cached.avatar_local_path, "/tmp/a.img",
            "前提:确实缓存过文件"
        );

        put(Some(""), 71); // 权威清除
        let after = store
            .get_user_avatar_cache(uid, 66)
            .expect("read cache")
            .expect("cache row");
        assert_eq!(after.avatar_cached_url, "", "cached url must be dropped");
        assert_eq!(
            after.avatar_local_path, "",
            "the stale file must stop being the UI source",
        );
    }

    /// 同量级的版本污染（好友关系版本 / 成员版本写进了 user 序列）没法靠数值认出来，
    /// 只能整体归零位置信息。这条钉住归零之后**两个性质同时成立**：
    ///
    /// 1. 权威更新能落地（否则那个用户的资料就永久冻结）；
    /// 2. 无版本写入仍然不能复活已清除的字段（否则修污染就等于开了另一个洞）。
    ///
    /// 之所以能同时成立，是因为「有没有权威快照」被拆到了 `profile_snapshot`，
    /// 不再借 `version > 0` 表达。
    #[test]
    fn zeroing_a_polluted_version_keeps_the_row_protected() {
        let store = test_store();
        let uid = "10139";
        store.ensure_user_storage(uid).expect("ensure storage");

        let put = |nickname: Option<&str>, avatar: Option<&str>, version: i64| {
            store
                .upsert_user(
                    uid,
                    &UpsertUserInput {
                        user_id: 44,
                        username: Some("acct".to_string()),
                        nickname: nickname.map(|s| s.to_string()),
                        alias: None,
                        avatar: avatar.map(|s| s.to_string()),
                        user_type: 0,
                        is_deleted: false,
                        channel_id: String::new(),
                        version,
                        updated_at: version,
                    },
                )
                .expect("upsert")
        };
        let row = || {
            store
                .list_users_by_ids(uid, &[44])
                .expect("read")
                .into_iter()
                .next()
                .expect("row")
        };

        // 权威资料到位,然后被权威清空头像。
        put(Some("Named"), Some("https://cdn/a.png"), 40);
        put(Some("Named"), Some(""), 41);
        assert_eq!(row().avatar, "");

        // 模拟同量级污染:一个来自别的序列的号码占住了 version。
        put(Some("Named"), None, 500);

        // 修复：位置归零（真实修复里由开库时统一做，这里直接改库等价）。
        {
            let conn = store.conn_for_user(uid).expect("conn");
            conn.execute("UPDATE \"user\" SET version = 0 WHERE user_id = 44", [])
                .expect("zero the polluted version");
        }

        // 1) 无版本写入仍然不能复活被清除的头像 —— profile_snapshot 还记着。
        put(Some("Resurrected"), Some("https://cdn/a.png"), 0);
        assert_eq!(row().avatar, "", "归零位置不得重开复活的口子");
        assert_eq!(row().nickname.as_deref(), Some("Named"));

        // 2) 真正的权威更新能落地 —— 这正是修复要解决的"资料冻结"。
        put(Some("Unfrozen"), None, 42);
        assert_eq!(
            row().nickname.as_deref(),
            Some("Unfrozen"),
            "归零之后权威更新必须能进来,否则这行永远冻着",
        );
    }

    /// 已经装在用户手机上的脏行要被修回来：旧 FFI 把毫秒时间戳写进了 `user.version`，
    /// 之后所有真实 sync_version 都比它小、永远进不来。开库时清一次。
    #[test]
    fn a_timestamp_left_in_the_version_column_is_repaired_on_open() {
        let store = test_store();
        let uid = "10136";
        store.ensure_user_storage(uid).expect("ensure storage");

        // 直接造出旧版本产生的脏行:版本是一个毫秒时间戳。
        store
            .upsert_user(
                uid,
                &UpsertUserInput {
                    user_id: 99,
                    username: Some("acct".to_string()),
                    nickname: Some("frozen".to_string()),
                    alias: None,
                    avatar: None,
                    user_type: 0,
                    is_deleted: false,
                    channel_id: String::new(),
                    version: 1_788_889_244_058,
                    updated_at: 1_788_889_244_058,
                },
            )
            .expect("seed polluted row");

        // 修复前:正常的实体同步进不来。
        store
            .upsert_user(
                uid,
                &UpsertUserInput {
                    user_id: 99,
                    username: None,
                    nickname: Some("fresh".to_string()),
                    alias: None,
                    avatar: None,
                    user_type: 0,
                    is_deleted: false,
                    channel_id: String::new(),
                    version: 61,
                    updated_at: 61,
                },
            )
            .expect("upsert");
        let blocked = store
            .list_users_by_ids(uid, &[99])
            .expect("read")
            .into_iter()
            .next()
            .expect("row")
            .nickname;
        assert_eq!(
            blocked.as_deref(),
            Some("frozen"),
            "前提:脏版本确实会挡住同步"
        );

        // 重开库 → 修复跑起来 → 同一条同步现在能落地。
        store.ensure_user_storage(uid).expect("reopen runs repair");
        store
            .upsert_user(
                uid,
                &UpsertUserInput {
                    user_id: 99,
                    username: None,
                    nickname: Some("fresh".to_string()),
                    alias: None,
                    avatar: None,
                    user_type: 0,
                    is_deleted: false,
                    channel_id: String::new(),
                    version: 61,
                    updated_at: 61,
                },
            )
            .expect("upsert after repair");
        let row = store
            .list_users_by_ids(uid, &[99])
            .expect("read")
            .into_iter()
            .next()
            .expect("row");
        assert_eq!(
            row.nickname.as_deref(),
            Some("fresh"),
            "修复后增量必须能持续生效"
        );
        assert_eq!(row.version, 61, "版本回到真实序列上");
    }

    /// 头像的「明确清除」必须能落地：用户删掉头像后不能还显示旧的。
    /// 与之相对，一个不带头像信息的部分写入(None)不得清空已有头像。
    #[test]
    fn an_explicit_empty_avatar_clears_while_an_absent_one_preserves() {
        let store = test_store();
        let uid = "10134";
        store.ensure_user_storage(uid).expect("ensure storage");

        let write = |avatar: Option<&str>, version: i64| {
            store
                .upsert_user(
                    uid,
                    &UpsertUserInput {
                        user_id: 78,
                        username: Some("someone".to_string()),
                        nickname: Some("Someone".to_string()),
                        alias: None,
                        avatar: avatar.map(|s| s.to_string()),
                        user_type: 0,
                        is_deleted: false,
                        channel_id: String::new(),
                        version,
                        updated_at: version,
                    },
                )
                .expect("upsert")
        };
        let avatar_now = || {
            store
                .list_users_by_ids(uid, &[78])
                .expect("read back")
                .into_iter()
                .next()
                .expect("user row")
                .avatar
        };

        write(Some("https://cdn/a.png"), 10);
        assert_eq!(avatar_now(), "https://cdn/a.png");

        write(None, 20); // 没带头像信息 → 保留
        assert_eq!(avatar_now(), "https://cdn/a.png");

        write(Some(""), 30); // 权威说没有头像 → 清除
        assert_eq!(
            avatar_now(),
            "",
            "an explicit empty avatar must clear the stored one"
        );
    }

    /// 同一次回归的另一半：即便旧资料**带着更大的版本号**（历史脏数据，或者一个
    /// 尚未升级的服务端仍在发好友关系版本），也不能让它把昵称抹成空。
    ///
    /// 这条锁的是 upsert 的字段语义：NULL = 没有这个字段的信息（保留原值），
    /// 空串 = 服务端明确说「此人没有昵称」（清除）。以前 `nickname=excluded.nickname`
    /// 一律照写，于是任何一个只知道账号名的写入方都会把昵称抹掉。
    #[test]
    fn a_null_field_preserves_what_is_stored_while_an_empty_string_clears_it() {
        let store = test_store();
        let uid = "10132";
        store.ensure_user_storage(uid).expect("ensure storage");

        let write = |nickname: Option<&str>, version: i64| {
            store
                .upsert_user(
                    uid,
                    &UpsertUserInput {
                        user_id: 41,
                        username: Some("someone".to_string()),
                        nickname: nickname.map(|s| s.to_string()),
                        alias: None,
                        avatar: Some(String::new()),
                        user_type: 0,
                        is_deleted: false,
                        channel_id: String::new(),
                        version,
                        updated_at: version,
                    },
                )
                .expect("upsert")
        };
        let read = || {
            store
                .list_users_by_ids(uid, &[41])
                .expect("read back")
                .into_iter()
                .next()
                .expect("user row")
                .nickname
        };

        write(Some("Nickname"), 10);
        assert_eq!(read().as_deref(), Some("Nickname"));

        write(None, 20); // 更高版本,但没有昵称信息 → 保留
        assert_eq!(read().as_deref(), Some("Nickname"));

        write(Some(""), 30); // 服务端明确说没有昵称 → 清除
        assert_eq!(read().as_deref(), Some(""));
    }

    /// 邀请码注册回归（真机 2026-09-08）：新用户绑码 → 服务端自动加好友 + 发欢迎语，
    /// 会话行先到、对端 user 后到，标题卡在「加载中」直到重启。
    ///
    /// 这里锁住修复所依赖的两条查询：
    /// 1. 缺 user 时该 DM 能被识别为「未就绪」（→ 触发定向补齐）；
    /// 2. user 一落库，就能反查出受影响的会话（→ 补发投影失效事件）。
    ///
    /// 少了第 2 条，补齐做了也白做——这正是原来的 bug：user 落库了，没人重算会话。
    #[test]
    fn a_dm_whose_peer_is_missing_is_unresolved_until_the_user_lands() {
        let store = test_store();
        let uid = "10101";
        store.ensure_user_storage(uid).expect("ensure storage");
        let peer_id: u64 = 22;
        let channel_id: u64 = 7001;

        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id,
                    channel_type: 1,
                    channel_name: String::new(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 1,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 100,
                    last_local_message_id: 0,
                    last_msg_content: "欢迎体验".to_string(),
                    version: 1,
                    peer_user_id: Some(peer_id),
                },
            )
            .expect("upsert dm channel");

        // 对端 user 还没到：标题算不出来 → **这一行不发布**（发布屏障），
        // 并被识别为未就绪，交给定向补齐。
        let rows = store.list_channels(uid, 20, 0).expect("list channels");
        assert!(
            rows.iter().all(|c| c.channel_id != channel_id),
            "对端未就绪的 DM 不该发布空壳行"
        );
        assert_eq!(
            store.unresolved_dm_peers(uid, 10).expect("unresolved"),
            vec![peer_id],
            "缺 user 的 DM 必须被识别出来，否则没人去补"
        );

        // user 落库后：反查得到受影响的会话，且标题立刻算得出来。
        store
            .upsert_user(
                uid,
                &UpsertUserInput {
                    user_id: peer_id,
                    username: Some("demo".to_string()),
                    nickname: Some("Demo".to_string()),
                    alias: None,
                    avatar: Some(String::new()),
                    user_type: 0,
                    is_deleted: false,
                    channel_id: String::new(),
                    version: 1,
                    updated_at: 1,
                },
            )
            .expect("upsert peer user");

        assert_eq!(
            store
                .dm_channels_for_peer(uid, peer_id)
                .expect("dm channels for peer"),
            vec![channel_id],
            "user 落库后必须能反查出依赖它的会话，否则投影永远不会重算"
        );
        assert!(
            store
                .unresolved_dm_peers(uid, 10)
                .expect("unresolved")
                .is_empty(),
            "user 已就位，不该再排队补齐"
        );
        let rows = store
            .list_channels(uid, 20, 0)
            .expect("list channels again");
        let row = rows
            .iter()
            .find(|c| c.channel_id == channel_id)
            .expect("dm row present");
        assert_eq!(row.channel_name, "Demo");
    }

    /// 定向补齐的完成判据必须看**目标实体**，不能看 RPC 返回码：服务端可能因为
    /// 可见性遮蔽或实体尚未生成返回空页，那时请求成功、依赖仍然缺着。判成完成，
    /// 这个对端就再也不会被重试。
    ///
    /// 判据也必须与 `list_channels` 解析标题的口径一致——有行但三个名字字段全空，
    /// 标题依然算不出来，那就**不算**就绪。
    #[test]
    fn a_user_row_without_any_name_is_not_considered_resolved() {
        let store = test_store();
        let uid = "10104";
        store.ensure_user_storage(uid).expect("ensure storage");

        assert!(
            !store.has_displayable_user(uid, 55).expect("missing user"),
            "本地没有这行 user 时不能算就绪"
        );

        // 有行、但 alias/nickname/username 全空 —— 标题仍然算不出来。
        store
            .upsert_user(
                uid,
                &UpsertUserInput {
                    user_id: 55,
                    username: Some(String::new()),
                    nickname: Some(String::new()),
                    alias: None,
                    avatar: Some(String::new()),
                    user_type: 0,
                    is_deleted: false,
                    channel_id: String::new(),
                    version: 1,
                    updated_at: 1,
                },
            )
            .expect("upsert empty user");
        assert!(
            !store.has_displayable_user(uid, 55).expect("empty names"),
            "名字全空的 user 行不能算就绪，否则会话标题永远是空的却不再重试"
        );

        // 只要有一个名字字段就算就绪：**头像不参与判定**，
        // 一张图片的网络故障不该让整条会话不可见。
        store
            .upsert_user(
                uid,
                &UpsertUserInput {
                    user_id: 55,
                    username: Some("peer55".to_string()),
                    nickname: None,
                    alias: None,
                    avatar: Some(String::new()),
                    user_type: 0,
                    is_deleted: false,
                    channel_id: String::new(),
                    version: 2,
                    updated_at: 2,
                },
            )
            .expect("upsert named user");
        assert!(store.has_displayable_user(uid, 55).expect("named user"));
    }

    /// 🔴 发布屏障的另一半：**已经展示过的会话，绝不能因为一次刷新失败而消失**。
    ///
    /// 「新会话未就绪就不发布」和「已有会话保持可见」是两个场景，必须同时成立。
    /// 判据选的是「名字算不算得出来」而不是「这次同步成没成功」——旧快照还在
    /// user 表里，名字照样算得出来，所以刷新失败只是名字停留在上一版，
    /// 会话、历史、未读一个都不会少。
    #[test]
    fn a_conversation_that_was_once_visible_survives_a_failed_refresh() {
        let store = test_store();
        let uid = "10105";
        store.ensure_user_storage(uid).expect("ensure storage");
        let peer_id: u64 = 66;
        let channel_id: u64 = 7005;

        store
            .upsert_user(
                uid,
                &UpsertUserInput {
                    user_id: peer_id,
                    username: Some("peer66".to_string()),
                    nickname: Some("旧昵称".to_string()),
                    alias: None,
                    avatar: Some(String::new()),
                    user_type: 0,
                    is_deleted: false,
                    channel_id: String::new(),
                    version: 1,
                    updated_at: 1,
                },
            )
            .expect("upsert peer");
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id,
                    channel_type: 1,
                    channel_name: String::new(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 3,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 100,
                    last_local_message_id: 0,
                    last_msg_content: "hi".to_string(),
                    version: 1,
                    peer_user_id: Some(peer_id),
                },
            )
            .expect("upsert dm");

        let rows = store.list_channels(uid, 20, 0).expect("list");
        let row = rows
            .iter()
            .find(|c| c.channel_id == channel_id)
            .expect("visible");
        assert_eq!(row.channel_name, "旧昵称");
        assert_eq!(row.unread_count, 3);

        // 模拟「资料刷新失败」：什么都没写进来，本地仍是旧快照。
        // 会话必须还在，名字仍是旧值，未读一条不少。
        let rows = store.list_channels(uid, 20, 0).expect("list again");
        let row = rows
            .iter()
            .find(|c| c.channel_id == channel_id)
            .expect("已展示的会话不能因为刷新失败而消失");
        assert_eq!(row.channel_name, "旧昵称");
        assert_eq!(row.unread_count, 3);
        // 也不该再被当成待补齐（本地有可用快照）。
        assert!(store
            .unresolved_dm_peers(uid, 10)
            .expect("unresolved")
            .is_empty());
    }

    /// 分页：未就绪的行在 LIMIT **之前**被过滤掉，请求 N 条就给 N 条可展示的。
    /// 放在 LIMIT 之后过滤会出现「要 3 条、前两条未就绪、只拿到 1 条」，
    /// 用户以为没有更多会话了（spec §5.5）。
    #[test]
    fn unready_rows_do_not_eat_into_the_requested_page_size() {
        let store = test_store();
        let uid = "10106";
        store.ensure_user_storage(uid).expect("ensure storage");

        // 交替插入：未就绪、就绪、未就绪、就绪…… 未就绪的排在更前面（时间戳更大）。
        for i in 0..6u64 {
            let peer = 700 + i;
            let ready = i % 2 == 1;
            if ready {
                store
                    .upsert_user(
                        uid,
                        &UpsertUserInput {
                            user_id: peer,
                            username: Some(format!("peer{peer}")),
                            nickname: None,
                            alias: None,
                            avatar: Some(String::new()),
                            user_type: 0,
                            is_deleted: false,
                            channel_id: String::new(),
                            version: 1,
                            updated_at: 1,
                        },
                    )
                    .expect("upsert peer");
            }
            store
                .upsert_channel(
                    uid,
                    &UpsertChannelInput {
                        channel_id: 7100 + i,
                        channel_type: 1,
                        channel_name: String::new(),
                        channel_remark: String::new(),
                        avatar: String::new(),
                        unread_count: 0,
                        top: 0,
                        mute: 0,
                        last_msg_timestamp: (100 - i) as i64,
                        last_local_message_id: 0,
                        last_msg_content: "x".to_string(),
                        version: 1,
                        peer_user_id: Some(peer),
                    },
                )
                .expect("upsert dm");
        }

        // 三条就绪的会话，请求 3 条必须拿到 3 条——不能被未就绪的行挤掉名额。
        let page = store.list_channels(uid, 3, 0).expect("page");
        assert_eq!(page.len(), 3, "未就绪行必须在 LIMIT 之前过滤掉");
        assert!(page.iter().all(|c| !c.channel_name.is_empty()));
        assert_eq!(store.unresolved_conversation_count(uid).expect("count"), 3);
    }

    /// 存量兼容：老版本把对端 uid 写进了 `channel_name`。反查依赖必须与
    /// `list_channels` 的解析口径一致，否则老会话补齐后依然刷不出名字。
    #[test]
    fn legacy_dm_rows_that_stored_uid_in_the_name_are_still_resolvable() {
        let store = test_store();
        let uid = "10102";
        store.ensure_user_storage(uid).expect("ensure storage");
        let peer_id: u64 = 33;
        let channel_id: u64 = 7002;

        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id,
                    channel_type: 1,
                    channel_name: peer_id.to_string(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 0,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 100,
                    last_local_message_id: 0,
                    last_msg_content: String::new(),
                    version: 1,
                    peer_user_id: None,
                },
            )
            .expect("upsert legacy dm channel");

        assert_eq!(
            store.unresolved_dm_peers(uid, 10).expect("unresolved"),
            vec![peer_id]
        );
        assert_eq!(
            store
                .dm_channels_for_peer(uid, peer_id)
                .expect("dm channels"),
            vec![channel_id]
        );
    }

    /// 群会话不依赖 DM 对端：群名以 `group` 实体为权威，不能被误判成待补齐，
    /// 否则每次读列表都会为群排一堆无意义的定向 user sync。
    #[test]
    fn group_channels_are_not_treated_as_unresolved_dms() {
        let store = test_store();
        let uid = "10103";
        store.ensure_user_storage(uid).expect("ensure storage");
        store
            .upsert_channel(
                uid,
                &UpsertChannelInput {
                    channel_id: 7003,
                    channel_type: 2,
                    channel_name: String::new(),
                    channel_remark: String::new(),
                    avatar: String::new(),
                    unread_count: 0,
                    top: 0,
                    mute: 0,
                    last_msg_timestamp: 1,
                    last_local_message_id: 0,
                    last_msg_content: String::new(),
                    version: 1,
                    peer_user_id: None,
                },
            )
            .expect("upsert group channel");
        assert!(store
            .unresolved_dm_peers(uid, 10)
            .expect("unresolved")
            .is_empty());
    }

    #[test]
    fn pending_timeline_mutation_survives_restart_and_orders_by_pts() {
        let store = test_store();
        let base = store.base_dir().to_path_buf();
        let uid = "pending-mutation-user";
        let later = PendingTimelineMutation {
            channel_id: 901,
            channel_type: 2,
            target_server_message_id: 902,
            event_id: 904,
            pts: 12,
            canonical_event: vec![4, 5, 6],
        };
        let earlier = PendingTimelineMutation {
            event_id: 903,
            pts: 11,
            canonical_event: vec![1, 2, 3],
            ..later.clone()
        };
        store
            .put_pending_timeline_mutation(uid, &later)
            .expect("put later mutation");
        store
            .put_pending_timeline_mutation(uid, &earlier)
            .expect("put earlier mutation");
        drop(store);

        let reopened = LocalStore::open_at(base.clone()).expect("reopen store");
        assert_eq!(
            reopened
                .list_pending_timeline_mutations(uid, 901, 2, 902)
                .expect("list pending mutations"),
            vec![earlier.clone(), later.clone()]
        );
        reopened
            .delete_pending_timeline_mutation(uid, &earlier)
            .expect("delete applied mutation");
        assert_eq!(
            reopened
                .list_pending_timeline_mutations(uid, 901, 2, 902)
                .expect("list remaining mutations"),
            vec![later]
        );
        drop(reopened);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn message_lookup_indexes_preserve_existing_pending_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.db");
        let open = || {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "key", &LocalStore::derive_encryption_key("42"))
                .unwrap();
            conn
        };
        {
            let mut conn = open();
            super::embedded::migrations::runner().run(&mut conn).unwrap();
            conn.execute_batch(
                "INSERT INTO message(channel_id, channel_type, server_message_id, pts)
                 VALUES(1,2,0,7),(1,2,0,7),(1,2,99,7),(1,2,100,6);",
            ).unwrap();
        }
        let store = LocalStore::open_at(dir.path().to_path_buf()).unwrap();
        for _ in 0..2 {
            store.init_user_db("42", &path).unwrap();
            let conn = open();
            assert!(!LocalStore::has_pre_baseline_ledger(&conn).unwrap());
            let count: i64 = conn.query_row("SELECT count(*) FROM message", [], |r| r.get(0)).unwrap();
            assert_eq!(count, 4);
            let lookup = "SELECT id FROM message WHERE server_message_id=?1 LIMIT 1";
            let preview = "SELECT m.id FROM message m WHERE m.channel_id=?1 AND m.channel_type=2
                ORDER BY COALESCE(m.pts,0) DESC,
                CASE WHEN COALESCE(m.server_message_id,0)<=0 THEN 1 ELSE 0 END DESC,
                COALESCE(m.server_message_id,0) DESC, m.id DESC LIMIT 1";
            for (query, arg, id, index) in [
                (lookup, 99, 3, "msg_lookup_server_id"),
                (preview, 1, 2, "msg_channel_preview"),
            ] {
                assert_eq!(conn.query_row(query, [arg], |r| r.get::<_, i64>(0)).unwrap(), id);
                let plan = conn.prepare(&format!("EXPLAIN QUERY PLAN {query}")).unwrap()
                    .query_map([arg], |r| r.get::<_, String>(3)).unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>().unwrap().join(" ");
                assert!(plan.contains(index) && !plan.contains("TEMP B-TREE"), "{plan}");
            }
        }
    }

    /// 🔴 1.0.0 beta1 之前建的本地库必须被**重建**，而不是让 refinery 报发散后
    /// 整体失败——那等于用户升级完就打不开数据库。
    ///
    /// 这条测试真的造一个"旧账本"：装作那台设备跑过合并前的迁移。
    #[test]
    fn a_pre_baseline_local_database_is_rebuilt_instead_of_failing_to_open() {
        let dir = std::env::temp_dir().join(format!(
            "privchat-baseline-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let db_path = dir.join("legacy.db");

        {
            // 真实的本地库是 SQLCipher 加密的，旧库同样如此——用同一把 key 造，
            // 否则测的是"打不开明文文件"，跟升级路径无关。
            let conn = Connection::open(&db_path).expect("open");
            conn.pragma_update(None, "key", &LocalStore::derive_encryption_key("42"))
                .expect("set key");
            // refinery 的账本表 + 一条编号远大于基线的旧迁移。
            conn.execute_batch(
                "CREATE TABLE refinery_schema_history (
                     version INT4 PRIMARY KEY,
                     name VARCHAR(255),
                     applied_on VARCHAR(255),
                     checksum VARCHAR(255));
                 INSERT INTO refinery_schema_history VALUES
                     (20241119070909, 'init', '', '0');
                 CREATE TABLE leftover_from_the_old_schema (x INTEGER);",
            )
            .expect("seed a pre-baseline ledger");
            assert!(
                LocalStore::has_pre_baseline_ledger(&conn).expect("probe"),
                "编号大于 1 的账本行就是「合并之前建的库」"
            );
        }

        let store = LocalStore::open_at(dir.clone()).expect("open store");
        store.init_user_db("42", &db_path).expect("重建而不是失败");

        let conn = Connection::open(&db_path).expect("reopen");
        conn.pragma_update(None, "key", &LocalStore::derive_encryption_key("42"))
            .expect("set key");
        let leftovers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'leftover_from_the_old_schema'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(leftovers, 0, "旧结构必须整个消失，而不是和基线混在一起");
        let has_message: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='message'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(has_message, 1, "基线必须建出来");
        assert!(
            !LocalStore::has_pre_baseline_ledger(&conn).expect("probe"),
            "重建之后账本里只该剩基线"
        );

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
