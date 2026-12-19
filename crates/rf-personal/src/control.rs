//! 账号策略验证、防回滚状态与 Git 控制面校验。
//!
//! 复用 `rf-account`（策略模型、签名信封、单调版本）与 `rf-git-control`（安全远端 URL、
//! 仓库名校验、一次性邀请账本），为 `rf-personal` 提供：
//! - [`Ed25519AdminVerifier`] 与 [`sign_ed25519`]：基于 Ed25519 的管理员签名校验；
//! - [`PolicyEnforcer`]：解析、验证并持久化 `policy.json` 的防回滚高水位；
//! - [`validate_shared_repo_spec`]：校验共享仓库简写或 HTTPS URL；
//! - [`InvitationStore`]：包装 `InvitationLedger`，校验一次性邀请 nonce 与过期时间。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rf_account::{
    Account, AccountId, AccountPolicy, AdministratorId, AdministratorPublicKey,
    AdministratorVerifier, KeyAlgorithm, PublicIdentity, SignedPolicyEnvelope, Timestamp,
};
use rf_git_control::{
    Invitation, InvitationError, InvitationId, InvitationLedger, RepositoryName, SafeRemoteUrl,
};
use rf_link::Fingerprint;
use rf_proto::CapabilitySet;
use serde::{Deserialize, Serialize};

use crate::{REPO, fingerprint_hex, write_private};

/// 账号仓库中可选的签名策略文件名。
pub(crate) const POLICY_FILE: &str = "policy.json";

const POLICY_EXT_DOMAIN: &[u8] = b"rustflows-policy-ext-v1";
const HEX: &[u8; 16] = b"0123456789abcdef";
const MISSING_POLICY_ERROR: &str = "账号仓库缺少 policy.json（防回滚保护保留上次策略状态）";

/// 基于 Ed25519 的账号管理员签名校验器。
///
/// 非 Ed25519 算法、公钥非 32 字节、签名非 64 字节或验签失败一律 fail-closed 返回 `false`。
#[derive(Debug, Default, Clone, Copy)]
pub struct Ed25519AdminVerifier;

impl AdministratorVerifier for Ed25519AdminVerifier {
    fn verify(
        &self,
        _administrator: AdministratorId,
        public_key: &PublicIdentity,
        message: &[u8],
        signature: &[u8],
    ) -> bool {
        if public_key.algorithm() != KeyAlgorithm::Ed25519 {
            return false;
        }
        let Ok(key_bytes) = <[u8; 32]>::try_from(public_key.key_material()) else {
            return false;
        };
        let Ok(sig_bytes) = <[u8; 64]>::try_from(signature) else {
            return false;
        };
        let Ok(verifying_key) = VerifyingKey::from_bytes(&key_bytes) else {
            return false;
        };
        let sig = Signature::from_bytes(&sig_bytes);
        verifying_key.verify(message, &sig).is_ok()
    }
}

/// 使用 32 字节 Ed25519 私钥种子对消息签名，返回 64 字节原始签名。
pub fn sign_ed25519(key_bytes: &[u8; 32], message: &[u8]) -> Vec<u8> {
    SigningKey::from_bytes(key_bytes)
        .sign(message)
        .to_bytes()
        .to_vec()
}

/// 校验共享仓库输入：
/// - 若包含 `://` 或以 `git@` 开头，则通过 `rf_git_control::SafeRemoteUrl` 校验（拒绝 `http://`、
///   `file://`、`git@`、内嵌 `user:pass` 凭据、空白/控制字符、查询/片段及 `..` 路径穿越），
///   返回规范化后的 URL；
/// - 否则按 RustFlows 现有简写语法校验（`owner`、`owner/repo` 及 `github:` / `gitee:` /
///   `gitlab:` / `gitea:` / `forgejo:` / `codeberg:` / `custom:` / `slot-N:` 前缀），使用
///   `rf_git_control::RepositoryName` 校验 `owner` 与 `repo` 段，返回去除首尾空白的原文。
pub fn validate_shared_repo_spec(spec: &str) -> Result<String, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("共享仓库地址不能为空".to_owned());
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("共享仓库地址不能包含空白或控制字符".to_owned());
    }
    if trimmed.contains("://") || trimmed.starts_with("git@") {
        let url =
            SafeRemoteUrl::parse(trimmed).map_err(|e| format!("共享仓库 URL 不合法：{e}"))?;
        if url.as_str().contains("..") {
            return Err("共享仓库 URL 不能包含路径穿越序列 ..".to_owned());
        }
        return Ok(url.as_str().to_owned());
    }
    if trimmed.contains('@')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains('\\')
    {
        return Err("共享仓库名称不能包含 @、?、# 或反斜杠".to_owned());
    }
    let body = trimmed.trim_end_matches('/');
    if body.is_empty() {
        return Err("共享仓库地址不能为空".to_owned());
    }
    let rest = if let Some((prefix, after)) = body.split_once(':') {
        let lower = prefix.to_ascii_lowercase();
        let valid_prefix = matches!(
            lower.as_str(),
            "github" | "gitee" | "gitlab" | "custom" | "gitea" | "forgejo" | "codeberg"
        ) || (lower.starts_with("slot-")
            && lower.len() > 5
            && lower[5..].bytes().all(|b| b.is_ascii_digit()));
        if !valid_prefix {
            return Err(format!("不支持的共享仓库平台前缀：{prefix}"));
        }
        if after.is_empty() {
            return Err("共享仓库名称不能为空".to_owned());
        }
        after
    } else {
        body
    };
    let (owner, repo) = match rest.split_once('/') {
        Some((o, r)) => (o, r),
        None => (rest, REPO),
    };
    validate_repo_segment("仓库拥有者", owner)?;
    validate_repo_segment("仓库名", repo)?;
    Ok(trimmed.to_owned())
}

fn validate_repo_segment(label: &str, segment: &str) -> Result<(), String> {
    if segment.contains("..") || segment.contains('/') {
        return Err(format!("{label}包含非法序列"));
    }
    // GitHub/Gitee 等托管平台允许大小写用户名与仓库名；rf-git-control 要求小写规范名，
    // 这里转小写后复用 RepositoryName::parse 检查长度、字符集、敏感标记与起止字符。
    let normalized = segment.to_ascii_lowercase();
    RepositoryName::parse(&normalized).map_err(|e| format!("{label}不合法：{e}"))?;
    Ok(())
}

/// `policy.json` 中的单条管理员签名。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicySignatureJson {
    /// 管理员 ID（32 位十六进制字符）。
    pub admin_id: String,
    /// Ed25519 签名（128 位十六进制字符）。
    pub signature_hex: String,
}

/// 账号仓库根目录下可选的 `policy.json` 文档。
///
/// 当 `revoked_fingerprints` 或 `groups` 非空时，必须附带 `policy_ext_signature_hex`，
/// 由至少一名受信任管理员对 [`PolicyDocument::extension_signing_bytes`] 生成 Ed25519 签名，
/// 防止拥有仓库写权限的攻击者伪造撤销列表或分组。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyDocument {
    /// 账号 ID（32 位十六进制字符）。
    pub account_id: String,
    /// 管理员映射：`AdministratorId` -> 64 位十六进制 Ed25519 公钥。
    pub administrators: BTreeMap<String, String>,
    /// `rf_account::AccountPolicy::canonical_bytes()` 的十六进制编码。
    pub policy_canonical_hex: String,
    /// 针对 `policy_canonical_hex` 解码字节的管理员签名列表（必须包含签发者签名）。
    pub signatures: Vec<PolicySignatureJson>,
    /// 被撤销的设备 SPKI 指纹列表（64 位十六进制字符）。
    #[serde(default)]
    pub revoked_fingerprints: Vec<String>,
    /// 设备分组：`分组名 -> 设备指纹或 ID 列表`。
    #[serde(default)]
    pub groups: BTreeMap<String, Vec<String>>,
    /// 可选的扩展字段 Ed25519 签名（128 位十六进制字符）；当撤销列表或分组非空时必填。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_ext_signature_hex: Option<String>,
}

impl PolicyDocument {
    /// 构造扩展字段（`revoked_fingerprints` 与 `groups`）的规范签名字节串。
    ///
    /// 格式：`b"rustflows-policy-ext-v1" || len || canonical_policy || len || sorted_revoked || len || sorted_groups`
    /// （所有长度均为 8 字节大端无符号整数；撤销指纹统一转为小写并排序去重；分组成员排序去重）。
    pub fn extension_signing_bytes(
        canonical_policy: &[u8],
        revoked_fingerprints: &[String],
        groups: &BTreeMap<String, Vec<String>>,
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(POLICY_EXT_DOMAIN.len() + 8 + canonical_policy.len() + 64);
        out.extend_from_slice(POLICY_EXT_DOMAIN);
        push_bytes(&mut out, canonical_policy);

        let revoked: BTreeSet<String> = revoked_fingerprints
            .iter()
            .map(|fp| fp.to_ascii_lowercase())
            .collect();
        out.extend_from_slice(&(revoked.len() as u64).to_be_bytes());
        for fp in &revoked {
            push_bytes(&mut out, fp.as_bytes());
        }

        out.extend_from_slice(&(groups.len() as u64).to_be_bytes());
        for (name, members) in groups {
            push_bytes(&mut out, name.as_bytes());
            let sorted: BTreeSet<&str> = members.iter().map(String::as_str).collect();
            out.extend_from_slice(&(sorted.len() as u64).to_be_bytes());
            for member in sorted {
                push_bytes(&mut out, member.as_bytes());
            }
        }
        out
    }
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// 当前已加载账号策略的只读摘要。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicySummary {
    /// 是否已有验证通过并生效的策略。
    pub active: bool,
    /// 当前策略版本号。
    pub revision: Option<u64>,
    /// 签发时间（Unix 秒）。
    pub issued_at: Option<u64>,
    /// 过期时间（Unix 秒）。
    pub expires_at: Option<u64>,
    /// 已撤销设备指纹数量。
    pub revoked_count: usize,
    /// 已配置分组数量。
    pub group_count: usize,
    /// 最近一次策略加载或防回滚校验错误。
    pub last_error: Option<String>,
}

/// 账号策略验证与防回滚执行器。
#[derive(Debug)]
pub struct PolicyEnforcer {
    state_path: Option<PathBuf>,
    last_revision: u64,
    last_issued_at: u64,
    last_hash_hex: Option<String>,
    pinned_account_id: Option<AccountId>,
    pinned_admins: BTreeMap<AdministratorId, [u8; 32]>,
    account: Option<Account>,
    revoked: HashSet<String>,
    groups: BTreeMap<String, Vec<String>>,
    max_caps: Option<CapabilitySet>,
    summary: PolicySummary,
}

impl PolicyEnforcer {
    /// 打开策略执行器；若 `state_path` 存在则加载已持久化的防回滚高水位，缺失或损坏时忽略。
    pub fn open(state_path: Option<PathBuf>) -> Self {
        let mut enforcer = Self {
            state_path,
            last_revision: 0,
            last_issued_at: 0,
            last_hash_hex: None,
            pinned_account_id: None,
            pinned_admins: BTreeMap::new(),
            account: None,
            revoked: HashSet::new(),
            groups: BTreeMap::new(),
            max_caps: None,
            summary: PolicySummary::default(),
        };
        if let Some(path) = &enforcer.state_path
            && let Ok(text) = std::fs::read_to_string(path)
        {
            let mut rev = 0u64;
            let mut issued = 0u64;
            let mut hash: Option<String> = None;
            let mut account_id: Option<AccountId> = None;
            let mut admins = BTreeMap::new();
            for line in text.lines() {
                let Some((k, v)) = line.split_once('=') else {
                    continue;
                };
                match k.trim() {
                    "revision" => {
                        if let Ok(n) = v.trim().parse::<u64>() {
                            rev = n;
                        }
                    }
                    "issued_at" => {
                        if let Ok(n) = v.trim().parse::<u64>() {
                            issued = n;
                        }
                    }
                    "hash" => {
                        let h = v.trim().to_ascii_lowercase();
                        if h.len() == 64 && decode_hex(&h).is_some() {
                            hash = Some(h);
                        }
                    }
                    "account_id" => {
                        if let Ok(id) = AccountId::parse(v.trim()) {
                            account_id = Some(id);
                        }
                    }
                    other => {
                        if let Some(admin_str) = other.strip_prefix("admin.")
                            && let Ok(admin_id) = AdministratorId::parse(admin_str.trim())
                            && let Some(bytes) = decode_hex(v.trim())
                            && let Ok(key) = <[u8; 32]>::try_from(bytes.as_slice())
                        {
                            admins.insert(admin_id, key);
                        }
                    }
                }
            }
            if rev > 0 {
                enforcer.last_revision = rev;
                enforcer.last_issued_at = issued;
                enforcer.last_hash_hex = hash;
                enforcer.pinned_account_id = account_id;
                enforcer.pinned_admins = admins;
            }
        }
        enforcer
    }

    /// 解析、校验并应用 `policy.json`。
    ///
    /// - 失败时保持上一次有效策略状态（含撤销集合与防回滚水位）不变，仅更新 `summary.last_error`；
    /// - 若与当前已加载文档的 SHA-256 与版本完全一致，则视为幂等无操作并清除旧错误；
    /// - 重启后重新同步同一份 `policy.json` 会完整验签并恢复撤销集合与分组。
    pub fn apply_json(&mut self, json: &str, now_unix: u64) -> Result<PolicySummary, String> {
        match self.try_apply_json(json, now_unix) {
            Ok(summary) => Ok(summary),
            Err(err) => {
                self.summary.last_error = Some(err.clone());
                Err(err)
            }
        }
    }

    fn try_apply_json(&mut self, json: &str, now_unix: u64) -> Result<PolicySummary, String> {
        let hash_hex = sha256_hex(json.as_bytes());
        let doc: PolicyDocument =
            serde_json::from_str(json).map_err(|e| format!("无法解析 policy.json：{e}"))?;
        let account_id = AccountId::parse(&doc.account_id)
            .map_err(|e| format!("策略 account_id 无效：{e}"))?;
        if doc.administrators.is_empty() {
            return Err("策略必须至少声明一名管理员".to_owned());
        }

        let mut doc_admins = BTreeMap::new();
        for (id_str, key_hex) in &doc.administrators {
            let admin_id =
                AdministratorId::parse(id_str).map_err(|e| format!("管理员 ID 无效：{e}"))?;
            let key_bytes =
                decode_hex(key_hex).ok_or_else(|| format!("管理员 {id_str} 公钥十六进制无效"))?;
            let key_arr = <[u8; 32]>::try_from(key_bytes.as_slice())
                .map_err(|_| format!("管理员 {id_str} 公钥长度必须为 32 字节"))?;
            if VerifyingKey::from_bytes(&key_arr).is_err() {
                return Err(format!("管理员 {id_str} 公钥不是合法的 Ed25519 公钥"));
            }
            if doc_admins.insert(admin_id, key_arr).is_some() {
                return Err(format!("管理员 ID 重复：{admin_id}"));
            }
        }

        let canonical_bytes = decode_hex(&doc.policy_canonical_hex)
            .ok_or_else(|| "policy_canonical_hex 十六进制编码无效".to_owned())?;
        let policy = AccountPolicy::from_canonical_bytes(&canonical_bytes)
            .map_err(|e| format!("策略规范字节编码无效：{e}"))?;
        if policy.account() != account_id {
            return Err(format!(
                "策略内部账号 {} 与文档 account_id {} 不一致",
                policy.account(),
                account_id
            ));
        }

        let rev = policy.revision().get();
        let issued_at = policy.issued_at().as_secs();
        let is_same_persisted_doc = self.last_revision > 0
            && rev == self.last_revision
            && self.last_hash_hex.as_deref() == Some(hash_hex.as_str());

        if self.last_revision > 0 {
            if rev < self.last_revision {
                return Err(format!(
                    "拒绝回滚策略：收到版本 {rev}，低于已接受版本 {}",
                    self.last_revision
                ));
            }
            if rev == self.last_revision {
                if !is_same_persisted_doc {
                    return Err(format!(
                        "拒绝同版本篡改策略：版本 {rev} 的内容摘要与已接受策略不一致"
                    ));
                }
                if issued_at != self.last_issued_at {
                    return Err(format!(
                        "拒绝同版本异常策略：签发时间 {issued_at} 与已记录值 {} 不一致",
                        self.last_issued_at
                    ));
                }
                if self.account.is_some() {
                    self.summary.last_error = None;
                    return Ok(self.summary.clone());
                }
            } else if issued_at < self.last_issued_at {
                return Err(format!(
                    "拒绝策略签发时间回退：收到 {issued_at}，早于已接受时间 {}",
                    self.last_issued_at
                ));
            }
        }

        if let Some(pinned_account) = self.pinned_account_id
            && pinned_account != account_id
        {
            return Err(format!(
                "策略账号 {account_id} 与已固定账号 {pinned_account} 不一致"
            ));
        }

        let (mut candidate, active_admins) = if let Some(existing) = &self.account {
            (existing.clone(), self.pinned_admins.clone())
        } else if !self.pinned_admins.is_empty() {
            let acc = build_account(account_id, &self.pinned_admins)?;
            (acc, self.pinned_admins.clone())
        } else {
            let acc = build_account(account_id, &doc_admins)?;
            (acc, doc_admins)
        };

        if doc.signatures.is_empty() {
            return Err("策略缺少管理员签名".to_owned());
        }
        let verifier = Ed25519AdminVerifier;
        let mut seen_signers = HashSet::new();
        let mut issuer_sig: Option<Vec<u8>> = None;
        for entry in &doc.signatures {
            let admin_id = AdministratorId::parse(&entry.admin_id)
                .map_err(|e| format!("签名管理员 ID 无效：{e}"))?;
            if !seen_signers.insert(admin_id) {
                return Err(format!("存在重复的管理员签名：{admin_id}"));
            }
            let admin_pub = candidate
                .administrator(admin_id)
                .ok_or_else(|| format!("签名者 {admin_id} 不是受信任管理员"))?;
            let sig_bytes = decode_hex(&entry.signature_hex)
                .ok_or_else(|| format!("管理员 {admin_id} 的签名十六进制无效"))?;
            if !verifier.verify(admin_id, admin_pub.identity(), &canonical_bytes, &sig_bytes) {
                return Err(format!("管理员 {admin_id} 的策略签名验证失败"));
            }
            if admin_id == policy.issuer() {
                issuer_sig = Some(sig_bytes);
            }
        }
        let issuer_sig = issuer_sig.ok_or_else(|| {
            format!("策略签发者 {} 未出现在有效签名列表中", policy.issuer())
        })?;

        let envelope = SignedPolicyEnvelope::new(policy, issuer_sig)
            .map_err(|e| format!("策略签名信封无效：{e}"))?;
        let applied = candidate
            .apply_policy(&envelope, &verifier, Timestamp::from_secs(now_unix))
            .map_err(|e| format!("策略校验失败：{e}"))?;

        let mut revoked_set = HashSet::with_capacity(doc.revoked_fingerprints.len());
        for raw_fp in &doc.revoked_fingerprints {
            let normalized = raw_fp.to_ascii_lowercase();
            if normalized.len() != 64 || decode_hex(&normalized).is_none() {
                return Err(format!("策略中的撤销指纹格式无效：{raw_fp}"));
            }
            revoked_set.insert(normalized);
        }

        let mut groups_map = BTreeMap::new();
        for (name, members) in &doc.groups {
            if name.is_empty() || name.chars().any(char::is_control) {
                return Err("策略中的分组名称不能为空或包含控制字符".to_owned());
            }
            let mut sorted = BTreeSet::new();
            for member in members {
                if member.is_empty() || member.chars().any(char::is_control) {
                    return Err(format!("分组 {name} 中存在空或非法成员标识"));
                }
                sorted.insert(member.clone());
            }
            groups_map.insert(name.clone(), sorted.into_iter().collect());
        }

        let has_extensions = !revoked_set.is_empty() || !groups_map.is_empty();
        if has_extensions && doc.policy_ext_signature_hex.is_none() {
            return Err("策略包含撤销列表或分组，但缺少管理员扩展签名".to_owned());
        }
        if let Some(ext_sig_hex) = &doc.policy_ext_signature_hex {
            let ext_sig = decode_hex(ext_sig_hex)
                .ok_or_else(|| "策略扩展签名十六进制编码无效".to_owned())?;
            let ext_msg = PolicyDocument::extension_signing_bytes(
                &canonical_bytes,
                &doc.revoked_fingerprints,
                &doc.groups,
            );
            let verified = candidate.administrators().any(|admin| {
                verifier.verify(admin.id(), admin.identity(), &ext_msg, &ext_sig)
            });
            if !verified {
                return Err("策略扩展字段（撤销列表/分组）的管理员签名验证失败".to_owned());
            }
        }

        let state_changed = self.last_revision != rev
            || self.last_issued_at != issued_at
            || self.last_hash_hex.as_deref() != Some(hash_hex.as_str())
            || self.pinned_account_id != Some(account_id)
            || self.pinned_admins != active_admins;
        if state_changed && let Some(path) = &self.state_path {
            let mut text = format!(
                "revision={rev}\nissued_at={issued_at}\nhash={hash_hex}\naccount_id={account_id}\n"
            );
            for (admin_id, key) in &active_admins {
                text.push_str("admin.");
                text.push_str(&admin_id.to_hex());
                text.push('=');
                text.push_str(&encode_hex(key));
                text.push('\n');
            }
            write_private(path, &text).map_err(|e| format!("无法保存策略防回滚状态：{e}"))?;
        }

        self.last_revision = rev;
        self.last_issued_at = issued_at;
        self.last_hash_hex = Some(hash_hex);
        self.pinned_account_id = Some(account_id);
        self.pinned_admins = active_admins;
        self.account = Some(candidate);
        self.revoked = revoked_set;
        self.groups = groups_map;
        self.max_caps = Some(applied.max_capabilities());
        self.summary = PolicySummary {
            active: true,
            revision: Some(applied.revision().get()),
            issued_at: Some(applied.issued_at().as_secs()),
            expires_at: Some(applied.expires_at().as_secs()),
            revoked_count: self.revoked.len(),
            group_count: self.groups.len(),
            last_error: None,
        };
        Ok(self.summary.clone())
    }

    /// 账号仓库中 `policy.json` 返回不存在时调用。
    ///
    /// 从未启用过策略时静默忽略；若此前已接受过策略，则保留防回滚状态并记录错误。
    pub(crate) fn record_missing(&mut self) {
        if self.last_revision > 0 {
            self.summary.last_error = Some(MISSING_POLICY_ERROR.to_owned());
        }
    }

    /// 指定设备公钥指纹是否已被当前策略撤销。
    pub fn is_revoked(&self, fp: Fingerprint) -> bool {
        self.revoked.contains(&fingerprint_hex(fp))
    }

    /// 当前策略允许的最大能力集合（未加载策略时为 `None`）。
    pub fn max_capabilities(&self) -> Option<CapabilitySet> {
        self.max_caps
    }

    /// 当前策略摘要快照。
    pub fn summary(&self) -> PolicySummary {
        self.summary.clone()
    }

    /// 当前策略定义的设备分组映射。
    pub fn groups(&self) -> &BTreeMap<String, Vec<String>> {
        &self.groups
    }
}

/// 仅提取未验签 `policy.json` 中的声明版本号，用于在多备份通道间优先挑选最新候选。
pub(crate) fn peek_policy_revision(bytes: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(bytes).ok()?;
    let doc: PolicyDocument = serde_json::from_str(text).ok()?;
    let canonical = decode_hex(&doc.policy_canonical_hex)?;
    let policy = AccountPolicy::from_canonical_bytes(&canonical).ok()?;
    Some(policy.revision().get())
}

fn build_account(
    account_id: AccountId,
    admins: &BTreeMap<AdministratorId, [u8; 32]>,
) -> Result<Account, String> {
    let mut keys = Vec::with_capacity(admins.len());
    for (admin_id, key_bytes) in admins {
        let identity = PublicIdentity::new(KeyAlgorithm::Ed25519, key_bytes.to_vec())
            .map_err(|e| format!("构造管理员公钥身份失败：{e}"))?;
        keys.push(AdministratorPublicKey::new(*admin_id, identity));
    }
    Account::new(account_id, keys).map_err(|e| format!("构造账号管理员集合失败：{e}"))
}

/// 一次性设备邀请存储（基于 `rf_git_control::InvitationLedger`）。
#[derive(Debug, Default)]
pub struct InvitationStore {
    ledger: InvitationLedger,
}

impl InvitationStore {
    /// 创建空的邀请账本。
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一条一次性邀请；若在 `now_unix` 时已过期则直接拒绝。
    pub fn register(
        &mut self,
        invitation: Invitation,
        now_unix: u64,
    ) -> Result<(), InvitationError> {
        let now = Timestamp::from_secs(now_unix);
        if invitation.is_expired(now) {
            return Err(InvitationError::Expired(invitation.id()));
        }
        self.ledger.register(invitation)
    }

    /// 核验并一次性兑现邀请；`nonce` 不匹配时 fail-closed 且不消耗原邀请。
    pub fn redeem(
        &mut self,
        id: &InvitationId,
        nonce: &[u8; 16],
        now_unix: u64,
    ) -> Result<Invitation, InvitationError> {
        let now = Timestamp::from_secs(now_unix);
        let entry = self.ledger.validate(*id, now)?;
        if !constant_time_eq(entry.nonce(), nonce) {
            return Err(InvitationError::Unknown(*id));
        }
        self.ledger.consume(*id, now)
    }

    /// 尚未被兑现的邀请数量。
    pub fn active_count(&self) -> usize {
        self.ledger.outstanding().count()
    }
}

fn constant_time_eq(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 纯 Rust 无 `unsafe` 的 FIPS 180-4 SHA-256（避免修改 `rf-personal/Cargo.toml` 新增依赖）。
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for block in padded.chunks_exact(64) {
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut digest = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        let bytes = word.to_be_bytes();
        digest[i * 4..i * 4 + 4].copy_from_slice(&bytes);
    }
    encode_hex(&digest)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use rf_account::{DeviceId, PolicyRevision};
    use rf_git_provider::{Provider, RepoApi};
    use rf_link::Identity;
    use rf_proto::Capability;

    use super::*;
    use crate::memory::{MemoryHub, MemoryRepo};
    use crate::{Personal, unix_now};

    const ACCOUNT_HEX: &str = "00112233445566778899aabbccddeeff";
    const ADMIN_HEX: &str = "30212233445566778899aabbccddeeff";
    const OTHER_ADMIN_HEX: &str = "40212233445566778899aabbccddeeff";
    const DEVICE_HEX: &str = "10212233445566778899aabbccddeeff";
    const INV_HEX: &str = "a0212233445566778899aabbccddeeff";

    fn pubkey_hex(seed: &[u8; 32]) -> String {
        let vk = SigningKey::from_bytes(seed).verifying_key();
        encode_hex(vk.as_bytes())
    }

    fn make_policy_doc(
        admin_seed: &[u8; 32],
        revision: u64,
        issued: u64,
        expires: u64,
        revoked: Vec<String>,
        groups: BTreeMap<String, Vec<String>>,
        sign_ext: bool,
    ) -> PolicyDocument {
        let policy = AccountPolicy::new(
            AccountId::parse(ACCOUNT_HEX).unwrap(),
            PolicyRevision::new(revision).unwrap(),
            Timestamp::from_secs(issued),
            Timestamp::from_secs(expires),
            AdministratorId::parse(ADMIN_HEX).unwrap(),
            [Capability::View, Capability::Input].into_iter().collect(),
        )
        .unwrap();
        let canonical = policy.canonical_bytes();
        let sig = sign_ed25519(admin_seed, &canonical);
        let ext_sig = if sign_ext {
            let msg = PolicyDocument::extension_signing_bytes(&canonical, &revoked, &groups);
            Some(encode_hex(&sign_ed25519(admin_seed, &msg)))
        } else {
            None
        };
        PolicyDocument {
            account_id: ACCOUNT_HEX.to_owned(),
            administrators: BTreeMap::from([(ADMIN_HEX.to_owned(), pubkey_hex(admin_seed))]),
            policy_canonical_hex: encode_hex(&canonical),
            signatures: vec![PolicySignatureJson {
                admin_id: ADMIN_HEX.to_owned(),
                signature_hex: encode_hex(&sig),
            }],
            revoked_fingerprints: revoked,
            groups,
            policy_ext_signature_hex: ext_sig,
        }
    }

    fn temp_state_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rf-personal-control-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("policy-state.txt")
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn valid_ed25519_policy_document_succeeds() {
        let seed = [7u8; 32];
        let doc = make_policy_doc(&seed, 1, 100, 1000, Vec::new(), BTreeMap::new(), false);
        let json = serde_json::to_string(&doc).unwrap();
        let mut enforcer = PolicyEnforcer::open(None);
        let summary = enforcer.apply_json(&json, 200).unwrap();
        assert_eq!(
            summary,
            PolicySummary {
                active: true,
                revision: Some(1),
                issued_at: Some(100),
                expires_at: Some(1000),
                revoked_count: 0,
                group_count: 0,
                last_error: None,
            }
        );
        assert_eq!(
            enforcer.max_capabilities(),
            Some([Capability::View, Capability::Input].into_iter().collect())
        );
    }

    #[test]
    fn verifier_fails_closed_on_bad_lengths_and_algorithms() {
        let verifier = Ed25519AdminVerifier;
        let admin = AdministratorId::parse(ADMIN_HEX).unwrap();
        let short_key = PublicIdentity::new(KeyAlgorithm::Ed25519, vec![1; 16]).unwrap();
        assert!(!verifier.verify(admin, &short_key, b"msg", &[0u8; 64]));

        let wrong_alg = PublicIdentity::new(KeyAlgorithm::Sm2, vec![1; 32]).unwrap();
        assert!(!verifier.verify(admin, &wrong_alg, b"msg", &[0u8; 64]));

        let seed = [9u8; 32];
        let vk = SigningKey::from_bytes(&seed).verifying_key();
        let good_key = PublicIdentity::new(KeyAlgorithm::Ed25519, vk.as_bytes().to_vec()).unwrap();
        assert!(!verifier.verify(admin, &good_key, b"msg", &[0u8; 63]));
        assert!(!verifier.verify(admin, &good_key, b"msg", &[0u8; 65]));
    }

    #[test]
    fn tampered_policy_wrong_key_and_malformed_signature_fail() {
        let seed = [11u8; 32];
        let wrong_seed = [22u8; 32];

        // 篡改规范策略字节（将 capability 位改掉）。
        let mut tampered = make_policy_doc(&seed, 1, 100, 1000, Vec::new(), BTreeMap::new(), false);
        let alt_policy = AccountPolicy::new(
            AccountId::parse(ACCOUNT_HEX).unwrap(),
            PolicyRevision::new(1).unwrap(),
            Timestamp::from_secs(100),
            Timestamp::from_secs(1000),
            AdministratorId::parse(ADMIN_HEX).unwrap(),
            [Capability::View].into_iter().collect(),
        )
        .unwrap();
        tampered.policy_canonical_hex = encode_hex(&alt_policy.canonical_bytes());
        let mut enforcer = PolicyEnforcer::open(None);
        assert!(enforcer
            .apply_json(&serde_json::to_string(&tampered).unwrap(), 200)
            .is_err());
        assert!(!enforcer.summary().active);
        assert!(enforcer.summary().last_error.is_some());

        // 使用错误管理员私钥签名。
        let mut wrong_key = make_policy_doc(&seed, 1, 100, 1000, Vec::new(), BTreeMap::new(), false);
        let canonical = decode_hex(&wrong_key.policy_canonical_hex).unwrap();
        wrong_key.signatures[0].signature_hex = encode_hex(&sign_ed25519(&wrong_seed, &canonical));
        assert!(enforcer
            .apply_json(&serde_json::to_string(&wrong_key).unwrap(), 200)
            .is_err());

        // 未注册管理员 ID。
        let mut unknown_admin =
            make_policy_doc(&seed, 1, 100, 1000, Vec::new(), BTreeMap::new(), false);
        unknown_admin.signatures[0].admin_id = OTHER_ADMIN_HEX.to_owned();
        assert!(enforcer
            .apply_json(&serde_json::to_string(&unknown_admin).unwrap(), 200)
            .is_err());

        // 格式错误签名。
        let mut bad_sig = make_policy_doc(&seed, 1, 100, 1000, Vec::new(), BTreeMap::new(), false);
        bad_sig.signatures[0].signature_hex = "not-hex!".to_owned();
        assert!(enforcer
            .apply_json(&serde_json::to_string(&bad_sig).unwrap(), 200)
            .is_err());
    }

    #[test]
    fn extension_signature_protects_revocations_and_groups() {
        let seed = [3u8; 32];
        let fp = Fingerprint::from_bytes([0xab; 32]);
        let fp_hex = fingerprint_hex(fp);
        let groups = BTreeMap::from([("eng".to_owned(), vec![fp_hex.clone()])]);

        // 有效扩展签名通过（撤销指纹顺序与大小写不同也能规范验签）。
        let mut doc = make_policy_doc(
            &seed,
            1,
            100,
            1000,
            vec![fp_hex.to_ascii_uppercase()],
            groups.clone(),
            true,
        );
        let mut enforcer = PolicyEnforcer::open(None);
        let summary = enforcer
            .apply_json(&serde_json::to_string(&doc).unwrap(), 200)
            .unwrap();
        assert_eq!(summary.revoked_count, 1);
        assert_eq!(summary.group_count, 1);
        assert!(enforcer.is_revoked(fp));
        assert_eq!(enforcer.groups(), &groups);

        // 缺少扩展签名拒绝。
        let unsigned = make_policy_doc(&seed, 1, 100, 1000, vec![fp_hex.clone()], groups, false);
        let mut fresh = PolicyEnforcer::open(None);
        assert!(fresh
            .apply_json(&serde_json::to_string(&unsigned).unwrap(), 200)
            .is_err());

        // 篡改 revoked_fingerprints 拒绝。
        doc.revoked_fingerprints.push("cd".repeat(32));
        let mut fresh2 = PolicyEnforcer::open(None);
        assert!(fresh2
            .apply_json(&serde_json::to_string(&doc).unwrap(), 200)
            .is_err());
        assert!(!fresh2.summary().active);
    }

    #[test]
    fn anti_rollback_and_idempotent_resync_across_restart() {
        let seed = [5u8; 32];
        let path = temp_state_path("rollback");
        let fp = Fingerprint::from_bytes([0x12; 32]);
        let fp_hex = fingerprint_hex(fp);
        let groups = BTreeMap::from([("ops".to_owned(), vec![fp_hex.clone()])]);

        let doc2 = make_policy_doc(&seed, 2, 200, 2000, vec![fp_hex.clone()], groups, true);
        let json2 = serde_json::to_string(&doc2).unwrap();

        let mut enforcer = PolicyEnforcer::open(Some(path.clone()));
        assert!(enforcer.apply_json(&json2, 300).is_ok());

        // 内存内幂等重复同步相同文档应成功。
        assert!(enforcer.apply_json(&json2, 350).is_ok());
        assert_eq!(enforcer.summary().last_error, None);

        // 低版本拒绝。
        let doc1 = make_policy_doc(&seed, 1, 100, 2000, Vec::new(), BTreeMap::new(), false);
        assert!(enforcer
            .apply_json(&serde_json::to_string(&doc1).unwrap(), 360)
            .is_err());
        assert_eq!(enforcer.summary().revision, Some(2));
        assert!(enforcer.is_revoked(fp));

        // 同版本不同内容（即便签名合法）拒绝。
        let doc2_mod = make_policy_doc(&seed, 2, 200, 2000, Vec::new(), BTreeMap::new(), false);
        assert!(enforcer
            .apply_json(&serde_json::to_string(&doc2_mod).unwrap(), 360)
            .is_err());
        assert!(enforcer.is_revoked(fp));

        // 模拟进程重启：重新同步完全相同的 policy.json 应成功并恢复 revoked/groups。
        let mut reloaded = PolicyEnforcer::open(Some(path.clone()));
        assert!(!reloaded.is_revoked(fp));
        let summary = reloaded.apply_json(&json2, 400).unwrap();
        assert!(summary.active);
        assert_eq!(summary.revision, Some(2));
        assert_eq!(summary.revoked_count, 1);
        assert!(reloaded.is_revoked(fp));
        assert_eq!(reloaded.groups().len(), 1);

        // 重启后同样拒绝低版本与同版本篡改。
        let mut reloaded2 = PolicyEnforcer::open(Some(path.clone()));
        assert!(reloaded2
            .apply_json(&serde_json::to_string(&doc1).unwrap(), 400)
            .is_err());
        assert!(reloaded2
            .apply_json(&serde_json::to_string(&doc2_mod).unwrap(), 400)
            .is_err());

        // 仓库中 policy.json 消失时保留防回滚错误并保留撤销状态。
        reloaded.record_missing();
        assert!(reloaded.summary().last_error.is_some());
        assert!(reloaded.is_revoked(fp));

        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn validate_shared_repo_spec_accepts_valid_and_rejects_unsafe() {
        for ok in [
            "alice",
            "alice/rustflows-team",
            "  Alice/RustFlows_Team  ",
            "github:alice/team",
            "gitee:alice/team",
            "gitlab:alice/team",
            "codeberg:alice/team",
            "gitea:alice/team",
            "forgejo:alice/team",
            "custom:alice/team",
            "slot-1:alice/team",
            "https://github.com/alice/rustflows-team.git",
            "https://git.example.com:8443/alice/team",
        ] {
            let res = validate_shared_repo_spec(ok);
            assert!(res.is_ok(), "应接受 {ok:?}，实际失败：{res:?}");
        }

        for bad in [
            "",
            "   ",
            "http://github.com/alice/team",
            "https://user:pass@github.com/alice/team",
            "file:///etc/passwd",
            "git@github.com:alice/team.git",
            "https://github.com/alice/../team",
            "alice/../team",
            "../team",
            "alice/team/extra",
            "alice/team?foo=1",
            "alice/team#frag",
            "alice@evil/team",
            "alice /team",
            "alice/te\nam",
            "alice/team\x00",
            "unknown:alice/team",
            "slot-:alice/team",
        ] {
            let res = validate_shared_repo_spec(bad);
            assert!(res.is_err(), "应拒绝 {bad:?}，实际通过：{res:?}");
        }
    }

    #[test]
    fn invitation_store_redeems_once_and_rejects_replay_wrong_nonce_and_expiry() {
        let id = InvitationId::parse(INV_HEX).unwrap();
        let nonce = [0x42u8; 16];
        let inv = Invitation::new(
            id,
            AccountId::parse(ACCOUNT_HEX).unwrap(),
            DeviceId::parse(DEVICE_HEX).unwrap(),
            [Capability::View].into_iter().collect(),
            Timestamp::from_secs(100),
            Timestamp::from_secs(200),
            nonce,
        )
        .unwrap();

        let mut store = InvitationStore::new();
        assert_eq!(store.active_count(), 0);
        store.register(inv.clone(), 100).unwrap();
        assert_eq!(store.active_count(), 1);

        // 错误 nonce 不应兑现也不应消耗原邀请。
        assert_eq!(
            store.redeem(&id, &[0x99u8; 16], 150).unwrap_err(),
            InvitationError::Unknown(id)
        );
        assert_eq!(store.active_count(), 1);

        // 正确 nonce 兑现成功。
        let redeemed = store.redeem(&id, &nonce, 150).unwrap();
        assert_eq!(redeemed.id(), id);
        assert_eq!(store.active_count(), 0);

        // 重放拒绝。
        assert!(matches!(
            store.redeem(&id, &nonce, 151).unwrap_err(),
            InvitationError::AlreadyConsumed { .. }
        ));

        // 过期邀请在登记或兑现时均拒绝。
        let mut store_exp = InvitationStore::new();
        assert_eq!(
            store_exp.register(inv.clone(), 200).unwrap_err(),
            InvitationError::Expired(id)
        );
        store_exp.register(inv, 100).unwrap();
        assert_eq!(
            store_exp.redeem(&id, &nonce, 200).unwrap_err(),
            InvitationError::Expired(id)
        );
    }

    #[test]
    fn personal_sync_loads_policy_and_blocks_revoked_same_account_peer() {
        let hub = MemoryHub::default();
        let make = |name: &str| {
            let dir = std::env::temp_dir().join(format!(
                "rf-personal-policy-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let h = hub.clone();
            let logged = Arc::new(AtomicBool::new(true));
            let p = Personal::with_backend(
                &dir,
                "macOS",
                Box::new(move |prov| {
                    (prov == Provider::GitHub && logged.load(std::sync::atomic::Ordering::SeqCst))
                        .then(|| "alice".to_owned())
                }),
                Box::new(move |_, token| {
                    Box::new(MemoryRepo {
                        hub: h.clone(),
                        token,
                    }) as Box<dyn RepoApi>
                }),
            );
            (p, dir)
        };
        let sync = |p: &Personal| {
            p.sync();
            let deadline = Instant::now() + Duration::from_secs(5);
            while p.view().busy && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        let (a, da) = make("a");
        let (b, db) = make("b");
        let fp_b = Identity::load_or_create(&db.join("identity"))
            .unwrap()
            .fingerprint();

        sync(&a);
        sync(&b);
        sync(&a);
        assert!(a.same_account(fp_b).is_some());
        assert!(!a.is_fingerprint_revoked(fp_b));
        assert!(!a.policy_summary().active);
        assert!(a.policy_summary().last_error.is_none());

        // 在账号仓库写入撤销设备 B 的签名 policy.json。
        let now = unix_now();
        let seed = [0x33u8; 32];
        let doc = make_policy_doc(
            &seed,
            1,
            now.saturating_sub(60),
            now.saturating_add(3600),
            vec![fingerprint_hex(fp_b)],
            BTreeMap::new(),
            true,
        );
        hub.files.lock().unwrap().insert(
            format!("alice/{REPO}/{POLICY_FILE}"),
            (serde_json::to_vec(&doc).unwrap(), "pol1".to_owned()),
        );

        sync(&a);
        let summary = a.policy_summary();
        assert!(summary.active);
        assert_eq!(summary.revision, Some(1));
        assert_eq!(summary.revoked_count, 1);
        assert!(a.is_fingerprint_revoked(fp_b));
        assert!(a.same_account(fp_b).is_none());
        assert!(a.auto_accept(fp_b).is_none());

        // 不安全的共享仓库规格被拒绝。
        assert!(a.add_shared_repo("http://github.com/alice/team").is_err());
        assert!(a.add_shared_repo("alice/../team").is_err());

        let _ = std::fs::remove_dir_all(da);
        let _ = std::fs::remove_dir_all(db);
    }
}
