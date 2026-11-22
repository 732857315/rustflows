use std::collections::BTreeSet;
use std::fmt;

use crate::profile::ProfileId;

const MAX_RULES: usize = 64;
const POLICY_DOMAIN: &[u8] = b"rustflows-crypto-policy-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PolicyMode {
    Allow,
    Prefer,
    Require,
}

impl PolicyMode {
    pub const fn name(self) -> &'static str {
        match self {
            PolicyMode::Allow => "allow",
            PolicyMode::Prefer => "prefer",
            PolicyMode::Require => "require",
        }
    }

    pub const fn code(self) -> u8 {
        match self {
            PolicyMode::Allow => 1,
            PolicyMode::Prefer => 2,
            PolicyMode::Require => 3,
        }
    }

    pub const fn rank(self) -> u8 {
        match self {
            PolicyMode::Allow => 0,
            PolicyMode::Prefer => 1,
            PolicyMode::Require => 2,
        }
    }
}

impl fmt::Display for PolicyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileRule {
    profile: ProfileId,
    mode: PolicyMode,
}

impl ProfileRule {
    pub const fn new(profile: ProfileId, mode: PolicyMode) -> Self {
        ProfileRule { profile, mode }
    }

    pub const fn allow(profile: ProfileId) -> Self {
        ProfileRule::new(profile, PolicyMode::Allow)
    }

    pub const fn prefer(profile: ProfileId) -> Self {
        ProfileRule::new(profile, PolicyMode::Prefer)
    }

    pub const fn require(profile: ProfileId) -> Self {
        ProfileRule::new(profile, PolicyMode::Require)
    }

    pub const fn profile(self) -> ProfileId {
        self.profile
    }

    pub const fn mode(self) -> PolicyMode {
        self.mode
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyError {
    EmptyPolicy,
    TooManyRules { max: usize },
    DuplicateProfile(ProfileId),
    ConflictingRequirements { first: ProfileId, second: ProfileId },
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PolicyError::EmptyPolicy => f.write_str("crypto policy must contain at least one rule"),
            PolicyError::TooManyRules { max } => write!(f, "crypto policy exceeds {max} rules"),
            PolicyError::DuplicateProfile(id) => write!(f, "crypto policy repeats profile {id}"),
            PolicyError::ConflictingRequirements { first, second } => {
                write!(f, "crypto policy requires both {first} and {second}")
            }
        }
    }
}

impl std::error::Error for PolicyError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CryptoPolicy {
    rules: Vec<ProfileRule>,
}

impl CryptoPolicy {
    pub fn new<I>(rules: I) -> Result<Self, PolicyError>
    where
        I: IntoIterator<Item = ProfileRule>,
    {
        let rules: Vec<ProfileRule> = rules.into_iter().collect();
        if rules.is_empty() {
            return Err(PolicyError::EmptyPolicy);
        }
        if rules.len() > MAX_RULES {
            return Err(PolicyError::TooManyRules { max: MAX_RULES });
        }
        let mut seen = BTreeSet::new();
        let mut required: Option<ProfileId> = None;
        for rule in &rules {
            if !seen.insert(rule.profile) {
                return Err(PolicyError::DuplicateProfile(rule.profile));
            }
            if rule.mode == PolicyMode::Require {
                if let Some(first) = required {
                    return Err(PolicyError::ConflictingRequirements {
                        first,
                        second: rule.profile,
                    });
                }
                required = Some(rule.profile);
            }
        }
        Ok(CryptoPolicy { rules })
    }

    pub fn allow(profile: ProfileId) -> Self {
        CryptoPolicy {
            rules: vec![ProfileRule::allow(profile)],
        }
    }

    pub fn prefer(profile: ProfileId) -> Self {
        CryptoPolicy {
            rules: vec![ProfileRule::prefer(profile)],
        }
    }

    pub fn require(profile: ProfileId) -> Self {
        CryptoPolicy {
            rules: vec![ProfileRule::require(profile)],
        }
    }

    pub fn rules(&self) -> &[ProfileRule] {
        &self.rules
    }

    pub fn mode_for(&self, profile: ProfileId) -> Option<PolicyMode> {
        self.rules
            .iter()
            .find(|rule| rule.profile == profile)
            .map(|rule| rule.mode)
    }

    pub fn permits(&self, profile: ProfileId) -> bool {
        self.mode_for(profile).is_some()
    }

    pub fn required_profile(&self) -> Option<ProfileId> {
        self.rules
            .iter()
            .find(|rule| rule.mode == PolicyMode::Require)
            .map(|rule| rule.profile)
    }

    pub fn preference(&self, profile: ProfileId) -> Option<(PolicyMode, usize)> {
        self.rules
            .iter()
            .enumerate()
            .find(|(_, rule)| rule.profile == profile)
            .map(|(index, rule)| (rule.mode, index))
    }

    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut output = Vec::with_capacity(POLICY_DOMAIN.len() + 4 + self.rules.len() * 6);
        output.extend_from_slice(POLICY_DOMAIN);
        output.extend_from_slice(&(self.rules.len() as u32).to_be_bytes());
        for rule in &self.rules {
            output.push(rule.profile.kind().code());
            output.extend_from_slice(&rule.profile.version().get().to_be_bytes());
            output.push(rule.mode.code());
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{Profile, ProfileKind, ProfileVersion};

    fn intl() -> ProfileId {
        Profile::INTL.id()
    }

    fn hybrid() -> ProfileId {
        Profile::INTL_HYBRID.id()
    }

    fn tlcp() -> ProfileId {
        Profile::CN_TLCP.id()
    }

    #[test]
    fn policy_modes_rank_strictly() {
        assert!(PolicyMode::Allow < PolicyMode::Prefer);
        assert!(PolicyMode::Prefer < PolicyMode::Require);
        assert_eq!(PolicyMode::Require.rank(), 2);
    }

    #[test]
    fn policy_rejects_duplicates_and_conflicting_requirements() {
        assert_eq!(
            CryptoPolicy::new([ProfileRule::allow(intl()), ProfileRule::prefer(intl())])
                .unwrap_err(),
            PolicyError::DuplicateProfile(intl())
        );
        assert_eq!(
            CryptoPolicy::new([ProfileRule::require(intl()), ProfileRule::require(hybrid())])
                .unwrap_err(),
            PolicyError::ConflictingRequirements {
                first: intl(),
                second: hybrid()
            }
        );
        assert_eq!(
            CryptoPolicy::new(Vec::new()).unwrap_err(),
            PolicyError::EmptyPolicy
        );
    }

    #[test]
    fn policy_exposes_modes_and_preference_order() {
        let policy = CryptoPolicy::new([
            ProfileRule::prefer(hybrid()),
            ProfileRule::allow(intl()),
            ProfileRule::allow(tlcp()),
        ])
        .unwrap();
        assert_eq!(policy.mode_for(hybrid()), Some(PolicyMode::Prefer));
        assert_eq!(policy.preference(hybrid()), Some((PolicyMode::Prefer, 0)));
        assert!(policy.permits(tlcp()));
        assert_eq!(policy.required_profile(), None);
        assert!(!policy.canonical_bytes().is_empty());
    }

    #[test]
    fn version_participates_in_profile_identity() {
        let version_two = ProfileId::new(ProfileKind::Intl, ProfileVersion::new(2).unwrap());
        let policy =
            CryptoPolicy::new([ProfileRule::allow(intl()), ProfileRule::allow(version_two)]);
        assert!(policy.is_ok());
    }
}
