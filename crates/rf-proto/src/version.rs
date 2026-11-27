//! 版本与特性协商（README §10.1）。
//!
//! - ALPN 标识大版本；Hello 再次携带大版本以便校验；
//! - 小版本取双方较小值；
//! - 对端声明为 critical 但本地不认识的特性：失败关闭；
//! - 不认识的非 critical 特性：忽略；
//! - 本地声明为 required 的特性对端不支持：失败关闭。

use std::collections::BTreeSet;

use crate::capability::CapabilitySet;
use crate::msg::{CloseReason, FeatureOffer, Hello, HelloReply};

/// 协议第 1 大版本的 ALPN。
pub const ALPN_V1: &[u8] = b"rustflows/1";
/// 当前实现的大版本。
pub const PROTOCOL_MAJOR: u32 = 1;
/// 当前实现的小版本。
pub const PROTOCOL_MINOR: u32 = 0;
/// 单个 Hello 中特性数量上限。
pub const MAX_FEATURES: usize = 64;
/// 特性名长度上限。
pub const MAX_FEATURE_NAME_LEN: usize = 64;

/// 本地支持的一项特性。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFeature {
    /// 特性名。
    pub name: String,
    /// 对端必须支持，否则失败关闭。发出时对应 `critical = true`。
    pub required: bool,
}

impl LocalFeature {
    /// 可选特性。
    pub fn optional(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            required: false,
        }
    }

    /// 必需特性。
    pub fn required(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            required: true,
        }
    }
}

/// 平台标识长度上限。
pub const MAX_PLATFORM_LEN: usize = 16;

/// 本机操作系统标识（与 `std::env::consts::OS` 相同，例如 `macos`、`windows`）。
pub fn local_platform() -> String {
    std::env::consts::OS.to_owned()
}

/// 对端声明的平台标识：只接受短的小写 ASCII，其他一律视为未知（空）。
fn peer_platform(raw: &str) -> String {
    if raw.len() <= MAX_PLATFORM_LEN && raw.bytes().all(|b| b.is_ascii_lowercase()) {
        raw.to_owned()
    } else {
        String::new()
    }
}

/// 本地协议能力描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalProtocol {
    /// 大版本。
    pub major: u32,
    /// 小版本。
    pub minor: u32,
    /// 本机操作系统标识，随 Hello / HelloReply 发给对方。
    pub platform: String,
    /// 支持的特性。
    pub features: Vec<LocalFeature>,
}

impl Default for LocalProtocol {
    fn default() -> Self {
        Self {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
            platform: local_platform(),
            features: Vec::new(),
        }
    }
}

/// 协商结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Negotiated {
    /// 生效的小版本。
    pub minor: u32,
    /// 双方都支持的特性。
    pub features: BTreeSet<String>,
    /// 本机操作系统标识（被控端放进回复）。
    pub local_platform: String,
    /// 对端声明的操作系统标识；旧版本或无法识别时为空。
    pub peer_platform: String,
}

impl Negotiated {
    /// 是否启用某特性。
    pub fn has(&self, name: &str) -> bool {
        self.features.contains(name)
    }

    /// 被控端发回的回复。
    pub fn reply(&self) -> HelloReply {
        HelloReply {
            minor: self.minor,
            accepted_features: self.features.iter().cloned().collect(),
            platform: self.local_platform.clone(),
            ..HelloReply::default()
        }
    }
}

/// 协商失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NegotiationError {
    /// 大版本不同。
    #[error("major version mismatch: local {local}, peer {peer}")]
    MajorMismatch {
        /// 本地大版本。
        local: u32,
        /// 对端大版本。
        peer: u32,
    },
    /// 对端要求本地不认识的特性。
    #[error("peer requires unknown critical feature {0:?}")]
    UnknownCritical(String),
    /// 本地要求的特性对端不支持。
    #[error("peer does not support required feature {0:?}")]
    MissingRequired(String),
    /// 特性数量超限。
    #[error("too many features: {0}")]
    TooManyFeatures(usize),
    /// 特性名不合法。
    #[error("invalid feature name")]
    InvalidFeatureName,
    /// 特性重复。
    #[error("duplicate feature {0:?}")]
    DuplicateFeature(String),
    /// 对端接受了本地从未提出的特性。
    #[error("peer accepted a feature that was never offered: {0:?}")]
    UnofferedFeature(String),
    /// 对端选择的小版本高于本地。
    #[error("peer selected minor version {peer}, above local {local}")]
    MinorTooHigh {
        /// 本地小版本。
        local: u32,
        /// 对端选择的小版本。
        peer: u32,
    },
}

impl NegotiationError {
    /// 对应的关闭原因。
    pub fn close_reason(&self) -> CloseReason {
        match self {
            NegotiationError::MajorMismatch { .. } => CloseReason::VersionMismatch,
            NegotiationError::UnknownCritical(_) | NegotiationError::MissingRequired(_) => {
                CloseReason::FeatureMismatch
            }
            _ => CloseReason::ProtocolViolation,
        }
    }
}

fn valid_feature_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_FEATURE_NAME_LEN
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

impl LocalProtocol {
    fn supports(&self, name: &str) -> bool {
        self.features.iter().any(|f| f.name == name)
    }

    /// 本地的特性声明。
    pub fn offers(&self) -> Vec<FeatureOffer> {
        self.features
            .iter()
            .map(|f| FeatureOffer {
                name: f.name.clone(),
                critical: f.required,
            })
            .collect()
    }

    /// 控制端发出的 Hello。
    pub fn hello(&self, requested: CapabilitySet) -> Hello {
        Hello {
            major: self.major,
            minor: self.minor,
            features: self.offers(),
            requested_capabilities: requested.to_wire(),
            platform: self.platform.clone(),
            ..Hello::default()
        }
    }

    /// 被控端：根据收到的 Hello 协商。
    pub fn negotiate(&self, hello: &Hello) -> Result<Negotiated, NegotiationError> {
        if hello.major != self.major {
            return Err(NegotiationError::MajorMismatch {
                local: self.major,
                peer: hello.major,
            });
        }
        if hello.features.len() > MAX_FEATURES {
            return Err(NegotiationError::TooManyFeatures(hello.features.len()));
        }
        let mut seen = BTreeSet::new();
        let mut accepted = BTreeSet::new();
        for offer in &hello.features {
            if !valid_feature_name(&offer.name) {
                return Err(NegotiationError::InvalidFeatureName);
            }
            if !seen.insert(offer.name.as_str()) {
                return Err(NegotiationError::DuplicateFeature(offer.name.clone()));
            }
            if self.supports(&offer.name) {
                accepted.insert(offer.name.clone());
            } else if offer.critical {
                return Err(NegotiationError::UnknownCritical(offer.name.clone()));
            }
        }
        self.check_required(&accepted)?;
        Ok(Negotiated {
            minor: self.minor.min(hello.minor),
            features: accepted,
            local_platform: self.platform.clone(),
            peer_platform: peer_platform(&hello.platform),
        })
    }

    /// 控制端：校验被控端的回复。
    pub fn verify_reply(&self, reply: &HelloReply) -> Result<Negotiated, NegotiationError> {
        if reply.minor > self.minor {
            return Err(NegotiationError::MinorTooHigh {
                local: self.minor,
                peer: reply.minor,
            });
        }
        if reply.accepted_features.len() > MAX_FEATURES {
            return Err(NegotiationError::TooManyFeatures(
                reply.accepted_features.len(),
            ));
        }
        let mut accepted = BTreeSet::new();
        for name in &reply.accepted_features {
            if !valid_feature_name(name) {
                return Err(NegotiationError::InvalidFeatureName);
            }
            if !self.supports(name) {
                return Err(NegotiationError::UnofferedFeature(name.clone()));
            }
            if !accepted.insert(name.clone()) {
                return Err(NegotiationError::DuplicateFeature(name.clone()));
            }
        }
        self.check_required(&accepted)?;
        Ok(Negotiated {
            minor: reply.minor,
            features: accepted,
            local_platform: self.platform.clone(),
            peer_platform: peer_platform(&reply.platform),
        })
    }

    fn check_required(&self, accepted: &BTreeSet<String>) -> Result<(), NegotiationError> {
        match self
            .features
            .iter()
            .find(|f| f.required && !accepted.contains(&f.name))
        {
            Some(f) => Err(NegotiationError::MissingRequired(f.name.clone())),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proto(minor: u32, features: Vec<LocalFeature>) -> LocalProtocol {
        LocalProtocol {
            major: 1,
            minor,
            platform: "macos".to_owned(),
            features,
        }
    }

    #[test]
    fn platforms_travel_both_ways_and_junk_is_dropped() {
        let ctl = proto(0, vec![]);
        let mut agent = proto(0, vec![]);
        agent.platform = "windows".to_owned();
        let hello = ctl.hello(CapabilitySet::EMPTY);
        assert_eq!(hello.platform, "macos");
        let on_agent = agent.negotiate(&hello).unwrap();
        assert_eq!(on_agent.peer_platform, "macos");
        let reply = on_agent.reply();
        assert_eq!(reply.platform, "windows");
        assert_eq!(ctl.verify_reply(&reply).unwrap().peer_platform, "windows");
        // 旧版本不带平台；异常值不被采纳。
        for junk in ["", "Windows", "a-b", "x".repeat(17).as_str()] {
            let mut h = hello.clone();
            h.platform = junk.to_owned();
            assert_eq!(agent.negotiate(&h).unwrap().peer_platform, "");
        }
        assert_eq!(LocalProtocol::default().platform, std::env::consts::OS);
    }

    #[test]
    fn intersection_and_min_minor() {
        let ctl = proto(
            3,
            vec![LocalFeature::optional("a"), LocalFeature::optional("b")],
        );
        let agent = proto(
            2,
            vec![LocalFeature::optional("b"), LocalFeature::optional("c")],
        );
        let n = agent.negotiate(&ctl.hello(CapabilitySet::EMPTY)).unwrap();
        assert_eq!(n.minor, 2);
        assert_eq!(n.features.iter().collect::<Vec<_>>(), vec!["b"]);
        assert_eq!(ctl.verify_reply(&n.reply()).unwrap(), n);
    }

    #[test]
    fn unknown_critical_fails_closed() {
        let ctl = proto(0, vec![LocalFeature::required("future.thing")]);
        let agent = proto(0, vec![]);
        let err = agent
            .negotiate(&ctl.hello(CapabilitySet::EMPTY))
            .unwrap_err();
        assert_eq!(
            err,
            NegotiationError::UnknownCritical("future.thing".into())
        );
        assert_eq!(err.close_reason(), CloseReason::FeatureMismatch);
    }

    #[test]
    fn unknown_optional_is_ignored() {
        let ctl = proto(0, vec![LocalFeature::optional("future.thing")]);
        let agent = proto(0, vec![]);
        let n = agent.negotiate(&ctl.hello(CapabilitySet::EMPTY)).unwrap();
        assert!(n.features.is_empty());
    }

    #[test]
    fn responder_required_feature_missing() {
        let ctl = proto(0, vec![]);
        let agent = proto(0, vec![LocalFeature::required("input.hid.v1")]);
        assert_eq!(
            agent.negotiate(&ctl.hello(CapabilitySet::EMPTY)),
            Err(NegotiationError::MissingRequired("input.hid.v1".into()))
        );
    }

    #[test]
    fn major_mismatch() {
        let mut hello = LocalProtocol::default().hello(CapabilitySet::EMPTY);
        hello.major = 2;
        let err = LocalProtocol::default().negotiate(&hello).unwrap_err();
        assert_eq!(err.close_reason(), CloseReason::VersionMismatch);
    }

    #[test]
    fn malformed_hello_rejected() {
        let agent = proto(0, vec![LocalFeature::optional("a")]);
        let mut hello = proto(0, vec![]).hello(CapabilitySet::EMPTY);
        hello.features = vec![
            FeatureOffer {
                name: "a".into(),
                critical: false,
            },
            FeatureOffer {
                name: "a".into(),
                critical: false,
            },
        ];
        assert_eq!(
            agent.negotiate(&hello),
            Err(NegotiationError::DuplicateFeature("a".into()))
        );

        hello.features = vec![FeatureOffer {
            name: "Bad Name".into(),
            critical: false,
        }];
        assert_eq!(
            agent.negotiate(&hello),
            Err(NegotiationError::InvalidFeatureName)
        );

        hello.features = (0..=MAX_FEATURES)
            .map(|i| FeatureOffer {
                name: format!("f{i}"),
                critical: false,
            })
            .collect();
        assert!(matches!(
            agent.negotiate(&hello),
            Err(NegotiationError::TooManyFeatures(_))
        ));
    }

    #[test]
    fn reply_cannot_invent_features_or_raise_minor() {
        let ctl = proto(1, vec![LocalFeature::optional("a")]);
        let bad = HelloReply {
            minor: 1,
            accepted_features: vec!["zzz".into()],
            ..HelloReply::default()
        };
        assert_eq!(
            ctl.verify_reply(&bad),
            Err(NegotiationError::UnofferedFeature("zzz".into()))
        );
        let bad = HelloReply {
            minor: 2,
            accepted_features: vec![],
            ..HelloReply::default()
        };
        assert!(matches!(
            ctl.verify_reply(&bad),
            Err(NegotiationError::MinorTooHigh { .. })
        ));
    }

    #[test]
    fn reply_dropping_required_feature_rejected() {
        let ctl = proto(0, vec![LocalFeature::required("a")]);
        let reply = HelloReply {
            minor: 0,
            accepted_features: vec![],
            ..HelloReply::default()
        };
        assert_eq!(
            ctl.verify_reply(&reply),
            Err(NegotiationError::MissingRequired("a".into()))
        );
    }
}
