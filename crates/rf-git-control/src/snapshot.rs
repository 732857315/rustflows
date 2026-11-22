use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use rf_account::{
    AccountId, AccountPolicy, DeviceId, DeviceName, DeviceRecord, Fingerprint, GroupName,
    InvalidDeviceName, InvalidId, InvalidLabel, InvalidPolicy, InvalidPublicIdentity,
    InvalidRevocationReason, InvalidSignature, PolicyRevision, PublicIdentity, Revocation,
    RevocationReason, SignedPolicyEnvelope, Tag, Timestamp,
};
use rf_proto::CapabilitySet;

use crate::route::{InvalidRouteId, PrivacyMode, RouteId, RouteRecord, RouteTransport};
use crate::text::{decode_hex, encode_hex, escape_text, parse_u64, unescape_text};

const SNAPSHOT_VERSION: &str = "rustflows-control 1";
const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
const MAX_DEVICES: usize = 4096;
const MAX_ROUTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSnapshot {
    id: DeviceId,
    account: AccountId,
    identity: PublicIdentity,
    name: DeviceName,
    groups: BTreeSet<GroupName>,
    tags: BTreeSet<Tag>,
    capabilities: CapabilitySet,
    enrolled_at: Timestamp,
    revocation: Option<Revocation>,
}

impl DeviceSnapshot {
    pub fn from_record(record: &DeviceRecord) -> Self {
        DeviceSnapshot {
            id: record.id(),
            account: record.account(),
            identity: record.identity().clone(),
            name: record.name().clone(),
            groups: record.groups().clone(),
            tags: record.tags().clone(),
            capabilities: record.capabilities(),
            enrolled_at: record.enrolled_at(),
            revocation: record.revocation().cloned(),
        }
    }

    pub const fn id(&self) -> DeviceId {
        self.id
    }

    pub const fn account(&self) -> AccountId {
        self.account
    }

    pub fn identity(&self) -> &PublicIdentity {
        &self.identity
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.identity.fingerprint()
    }

    pub fn name(&self) -> &DeviceName {
        &self.name
    }

    pub fn groups(&self) -> &BTreeSet<GroupName> {
        &self.groups
    }

    pub fn tags(&self) -> &BTreeSet<Tag> {
        &self.tags
    }

    pub const fn capabilities(&self) -> CapabilitySet {
        self.capabilities
    }

    pub const fn enrolled_at(&self) -> Timestamp {
        self.enrolled_at
    }

    pub fn revocation(&self) -> Option<&Revocation> {
        self.revocation.as_ref()
    }

    pub fn is_revoked(&self) -> bool {
        self.revocation.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlSnapshot {
    account: AccountId,
    policy: SignedPolicyEnvelope,
    devices: BTreeMap<DeviceId, DeviceSnapshot>,
    routes: BTreeMap<RouteId, RouteRecord>,
}

impl ControlSnapshot {
    pub fn new<I, R>(
        account: AccountId,
        policy: SignedPolicyEnvelope,
        devices: I,
        routes: R,
    ) -> Result<Self, SnapshotError>
    where
        I: IntoIterator<Item = DeviceSnapshot>,
        R: IntoIterator<Item = RouteRecord>,
    {
        if policy.policy().account() != account {
            return Err(SnapshotError::AccountMismatch {
                expected: account,
                actual: policy.policy().account(),
            });
        }
        let mut device_map = BTreeMap::new();
        let mut fingerprints = BTreeSet::new();
        for device in devices {
            if device.account() != account {
                return Err(SnapshotError::DeviceAccountMismatch {
                    device: device.id(),
                    expected: account,
                    actual: device.account(),
                });
            }
            if device_map.len() >= MAX_DEVICES {
                return Err(SnapshotError::TooManyDevices { max: MAX_DEVICES });
            }
            if device_map.contains_key(&device.id()) {
                return Err(SnapshotError::DuplicateDevice(device.id()));
            }
            if !fingerprints.insert(device.fingerprint()) {
                return Err(SnapshotError::DuplicateIdentity(device.fingerprint()));
            }
            device_map.insert(device.id(), device);
        }
        let mut route_map = BTreeMap::new();
        for route in routes {
            if route_map.len() >= MAX_ROUTES {
                return Err(SnapshotError::TooManyRoutes { max: MAX_ROUTES });
            }
            if route_map.contains_key(route.id()) {
                return Err(SnapshotError::DuplicateRoute(route.id().clone()));
            }
            if !device_map.contains_key(&route.device()) {
                return Err(SnapshotError::UnknownRouteDevice {
                    route: route.id().clone(),
                    device: route.device(),
                });
            }
            route_map.insert(route.id().clone(), route);
        }
        Ok(ControlSnapshot {
            account,
            policy,
            devices: device_map,
            routes: route_map,
        })
    }

    pub const fn account(&self) -> AccountId {
        self.account
    }

    pub fn policy(&self) -> &SignedPolicyEnvelope {
        &self.policy
    }

    pub fn policy_value(&self) -> &AccountPolicy {
        self.policy.policy()
    }

    pub fn devices(&self) -> impl Iterator<Item = &DeviceSnapshot> {
        self.devices.values()
    }

    pub fn device(&self, id: DeviceId) -> Option<&DeviceSnapshot> {
        self.devices.get(&id)
    }

    pub fn device_count(&self) -> usize {
        self.devices.len()
    }

    pub fn routes(&self) -> impl Iterator<Item = &RouteRecord> {
        self.routes.values()
    }

    pub fn route(&self, id: &RouteId) -> Option<&RouteRecord> {
        self.routes.get(id)
    }

    pub fn route_count(&self) -> usize {
        self.routes.len()
    }

    pub fn encode(&self) -> Result<String, SnapshotError> {
        let policy = self.policy.policy();
        let mut output = String::new();
        output.push_str(SNAPSHOT_VERSION);
        output.push('\n');
        output.push_str(&format!("account {}\n", self.account));
        output.push_str(&format!(
            "policy {} {} {} {} {:016x} {}\n",
            policy.revision(),
            policy.issued_at(),
            policy.expires_at(),
            policy.issuer(),
            policy.max_capabilities().to_wire(),
            encode_hex(self.policy.signature())
        ));
        for device in self.devices.values() {
            output.push_str(&format!(
                "device {} {} {} {} {} {} {} {:016x} {} {} {}\n",
                device.id(),
                device.account(),
                device.identity().algorithm(),
                encode_hex(device.identity().key_material()),
                escape_text(device.name().as_str()),
                encode_labels(device.groups().iter().map(GroupName::as_str)),
                encode_labels(device.tags().iter().map(Tag::as_str)),
                device.capabilities().to_wire(),
                device.enrolled_at(),
                device.revocation().map_or_else(
                    || "-".to_owned(),
                    |revocation| revocation.revoked_at().to_string()
                ),
                encode_reason(device.revocation())
            ));
        }
        for route in self.routes.values() {
            output.push_str(&format!(
                "route {} {} {} {} {} {}\n",
                route.id(),
                route.device(),
                route.transport(),
                route
                    .relay_region()
                    .map_or("-", crate::route::RegionId::as_str),
                route.privacy(),
                if route.enabled() { "1" } else { "0" }
            ));
        }
        if output.len() > MAX_SNAPSHOT_BYTES {
            return Err(SnapshotError::TooLarge {
                size: output.len(),
                max: MAX_SNAPSHOT_BYTES,
            });
        }
        Ok(output)
    }

    pub fn decode(text: &str) -> Result<Self, SnapshotError> {
        if text.len() > MAX_SNAPSHOT_BYTES {
            return Err(SnapshotError::TooLarge {
                size: text.len(),
                max: MAX_SNAPSHOT_BYTES,
            });
        }
        let body = text
            .strip_suffix('\n')
            .ok_or(SnapshotError::MissingTerminator)?;
        let mut lines = body.split('\n').enumerate();
        let (_, header) = lines.next().ok_or(SnapshotError::InvalidHeader)?;
        if header != SNAPSHOT_VERSION {
            if header.starts_with("rustflows-control ") {
                return Err(SnapshotError::UnsupportedVersion);
            }
            return Err(SnapshotError::InvalidHeader);
        }
        let (_, account_line) = lines.next().ok_or(SnapshotError::InvalidHeader)?;
        let account_fields: Vec<&str> = account_line.split(' ').collect();
        expect_fields(2, &account_fields, 2)?;
        if account_fields[0] != "account" {
            return Err(SnapshotError::InvalidHeader);
        }
        let account = AccountId::parse(account_fields[1])?;

        let (_, policy_line) = lines.next().ok_or(SnapshotError::InvalidHeader)?;
        let policy_fields: Vec<&str> = policy_line.split(' ').collect();
        expect_fields(7, &policy_fields, 3)?;
        if policy_fields[0] != "policy" {
            return Err(SnapshotError::InvalidHeader);
        }
        let revision =
            PolicyRevision::parse(policy_fields[1]).ok_or(SnapshotError::InvalidField {
                line: 3,
                field: "policy revision",
            })?;
        let issued_at = Timestamp::from_secs(parse_u64(policy_fields[2]).ok_or(
            SnapshotError::InvalidField {
                line: 3,
                field: "policy issue time",
            },
        )?);
        let expires_at = Timestamp::from_secs(parse_u64(policy_fields[3]).ok_or(
            SnapshotError::InvalidField {
                line: 3,
                field: "policy expiry",
            },
        )?);
        let issuer = rf_account::AdministratorId::parse(policy_fields[4])?;
        let max_capabilities = CapabilitySet::from_wire(parse_caps(policy_fields[5]).ok_or(
            SnapshotError::InvalidField {
                line: 3,
                field: "capabilities",
            },
        )?)
        .map_err(|_| SnapshotError::InvalidField {
            line: 3,
            field: "capabilities",
        })?;
        let signature = decode_hex(policy_fields[6]).ok_or(SnapshotError::InvalidField {
            line: 3,
            field: "policy signature",
        })?;
        let policy = SignedPolicyEnvelope::new(
            AccountPolicy::new(
                account,
                revision,
                issued_at,
                expires_at,
                issuer,
                max_capabilities,
            )?,
            signature,
        )?;

        let mut devices = Vec::new();
        let mut routes = Vec::new();
        let mut routes_started = false;
        for (index, line) in lines {
            let line_number = index + 1;
            let fields: Vec<&str> = line.split(' ').collect();
            if fields.first() == Some(&"device") {
                if routes_started {
                    return Err(SnapshotError::InvalidLine { line: line_number });
                }
                devices.push(parse_device(&fields, line_number)?);
            } else if fields.first() == Some(&"route") {
                routes_started = true;
                routes.push(parse_route(&fields, line_number)?);
            } else {
                return Err(SnapshotError::InvalidLine { line: line_number });
            }
        }

        let snapshot = ControlSnapshot::new(account, policy, devices, routes)?;
        if snapshot.encode()? != text {
            return Err(SnapshotError::NonCanonical);
        }
        Ok(snapshot)
    }
}

fn parse_device(fields: &[&str], line: usize) -> Result<DeviceSnapshot, SnapshotError> {
    expect_fields(12, fields, line)?;
    let id = DeviceId::parse(fields[1])?;
    let account = AccountId::parse(fields[2])?;
    let algorithm =
        rf_account::KeyAlgorithm::parse(fields[3]).ok_or(SnapshotError::InvalidField {
            line,
            field: "key algorithm",
        })?;
    let key = decode_hex(fields[4]).ok_or(SnapshotError::InvalidField {
        line,
        field: "key material",
    })?;
    let identity = PublicIdentity::new(algorithm, key)?;
    let name_text = unescape_text(fields[5]).ok_or(SnapshotError::InvalidField {
        line,
        field: "device name",
    })?;
    let name = DeviceName::new(name_text)?;
    let groups = parse_labels::<GroupName>(fields[6], line, "groups")?;
    let tags = parse_labels::<Tag>(fields[7], line, "tags")?;
    let capabilities =
        CapabilitySet::from_wire(parse_caps(fields[8]).ok_or(SnapshotError::InvalidField {
            line,
            field: "capabilities",
        })?)
        .map_err(|_| SnapshotError::InvalidField {
            line,
            field: "capabilities",
        })?;
    let enrolled_at =
        Timestamp::from_secs(parse_u64(fields[9]).ok_or(SnapshotError::InvalidField {
            line,
            field: "enrollment time",
        })?);
    let revocation = if fields[10] == "-" {
        if fields[11] != "-" {
            return Err(SnapshotError::InvalidField {
                line,
                field: "revocation reason",
            });
        }
        None
    } else {
        let revoked_at =
            Timestamp::from_secs(parse_u64(fields[10]).ok_or(SnapshotError::InvalidField {
                line,
                field: "revocation time",
            })?);
        let reason = if fields[11] == "-" {
            None
        } else {
            let encoded = fields[11]
                .strip_prefix('r')
                .ok_or(SnapshotError::InvalidField {
                    line,
                    field: "revocation reason",
                })?;
            let text = unescape_text(encoded).ok_or(SnapshotError::InvalidField {
                line,
                field: "revocation reason",
            })?;
            Some(RevocationReason::new(text)?)
        };
        Some(Revocation::new(revoked_at, reason))
    };
    Ok(DeviceSnapshot {
        id,
        account,
        identity,
        name,
        groups,
        tags,
        capabilities,
        enrolled_at,
        revocation,
    })
}

fn parse_route(fields: &[&str], line: usize) -> Result<RouteRecord, SnapshotError> {
    expect_fields(7, fields, line)?;
    let id = RouteId::parse(fields[1])?;
    let device = DeviceId::parse(fields[2])?;
    let transport = RouteTransport::parse(fields[3]).ok_or(SnapshotError::InvalidField {
        line,
        field: "route transport",
    })?;
    let region = if fields[4] == "-" {
        None
    } else {
        Some(crate::route::RegionId::parse(fields[4])?)
    };
    let privacy = PrivacyMode::parse(fields[5]).ok_or(SnapshotError::InvalidField {
        line,
        field: "route privacy",
    })?;
    let enabled = match fields[6] {
        "0" => false,
        "1" => true,
        _ => {
            return Err(SnapshotError::InvalidField {
                line,
                field: "route enabled",
            });
        }
    };
    Ok(RouteRecord::new(
        id, device, transport, region, privacy, enabled,
    ))
}

fn expect_fields(expected: usize, fields: &[&str], line: usize) -> Result<(), SnapshotError> {
    if fields.len() != expected {
        return Err(SnapshotError::WrongFieldCount {
            line,
            expected,
            actual: fields.len(),
        });
    }
    Ok(())
}

fn parse_caps(text: &str) -> Option<u64> {
    if text.len() != 16 {
        return None;
    }
    let bytes = decode_hex(text)?;
    let array: [u8; 8] = bytes.try_into().ok()?;
    Some(u64::from_be_bytes(array))
}

fn encode_labels<'a>(labels: impl Iterator<Item = &'a str>) -> String {
    let joined = labels.collect::<Vec<_>>().join(",");
    if joined.is_empty() {
        "-".to_owned()
    } else {
        joined
    }
}

fn encode_reason(revocation: Option<&Revocation>) -> String {
    match revocation.and_then(Revocation::reason) {
        Some(reason) => format!("r{}", escape_text(reason.as_str())),
        None => "-".to_owned(),
    }
}

fn parse_labels<T>(
    field: &str,
    line: usize,
    field_name: &'static str,
) -> Result<BTreeSet<T>, SnapshotError>
where
    T: std::str::FromStr + Ord,
{
    if field == "-" {
        return Ok(BTreeSet::new());
    }
    let mut labels = BTreeSet::new();
    for part in field.split(',') {
        if part.is_empty() {
            return Err(SnapshotError::InvalidField {
                line,
                field: field_name,
            });
        }
        let label = part.parse::<T>().map_err(|_| SnapshotError::InvalidField {
            line,
            field: field_name,
        })?;
        if !labels.insert(label) {
            return Err(SnapshotError::InvalidField {
                line,
                field: field_name,
            });
        }
    }
    Ok(labels)
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("snapshot exceeds {size} bytes; limit is {max}")]
    TooLarge { size: usize, max: usize },
    #[error("snapshot must end with a newline")]
    MissingTerminator,
    #[error("snapshot header is invalid")]
    InvalidHeader,
    #[error("snapshot version is not supported")]
    UnsupportedVersion,
    #[error("snapshot line {line} is invalid")]
    InvalidLine { line: usize },
    #[error("snapshot line {line} has {actual} fields; expected {expected}")]
    WrongFieldCount {
        line: usize,
        expected: usize,
        actual: usize,
    },
    #[error("snapshot line {line} has an invalid {field}")]
    InvalidField { line: usize, field: &'static str },
    #[error("snapshot is not in canonical form")]
    NonCanonical,
    #[error("device {0} appears more than once")]
    DuplicateDevice(DeviceId),
    #[error("route {0} appears more than once")]
    DuplicateRoute(RouteId),
    #[error("snapshot exceeds {max} devices")]
    TooManyDevices { max: usize },
    #[error("snapshot exceeds {max} routes")]
    TooManyRoutes { max: usize },
    #[error("device identity {0} appears more than once")]
    DuplicateIdentity(Fingerprint),
    #[error("policy belongs to account {actual}; expected {expected}")]
    AccountMismatch {
        expected: AccountId,
        actual: AccountId,
    },
    #[error("device {device} belongs to account {actual}; expected {expected}")]
    DeviceAccountMismatch {
        device: DeviceId,
        expected: AccountId,
        actual: AccountId,
    },
    #[error("route {route} targets unknown device {device}")]
    UnknownRouteDevice { route: RouteId, device: DeviceId },
    #[error(transparent)]
    Id(#[from] InvalidId),
    #[error(transparent)]
    Identity(#[from] InvalidPublicIdentity),
    #[error(transparent)]
    DeviceName(#[from] InvalidDeviceName),
    #[error(transparent)]
    Label(#[from] InvalidLabel),
    #[error(transparent)]
    Reason(#[from] InvalidRevocationReason),
    #[error(transparent)]
    Policy(#[from] InvalidPolicy),
    #[error(transparent)]
    Signature(#[from] InvalidSignature),
    #[error(transparent)]
    RouteId(#[from] InvalidRouteId),
}

impl fmt::Display for DeviceSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.name, self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rf_account::{AdministratorId, DeviceName, GroupName, KeyAlgorithm, PolicyRevision, Tag};
    use rf_proto::Capability;

    const ACCOUNT: &str = "00112233445566778899aabbccddeeff";
    const DEVICE: &str = "10212233445566778899aabbccddeeff";
    const DEVICE_TWO: &str = "20212233445566778899aabbccddeeff";
    const ADMIN: &str = "30212233445566778899aabbccddeeff";

    fn policy() -> SignedPolicyEnvelope {
        SignedPolicyEnvelope::new(
            AccountPolicy::new(
                AccountId::parse(ACCOUNT).unwrap(),
                PolicyRevision::new(7).unwrap(),
                Timestamp::from_secs(100),
                Timestamp::from_secs(1000),
                AdministratorId::parse(ADMIN).unwrap(),
                [Capability::View, Capability::Input].into_iter().collect(),
            )
            .unwrap(),
            b"signature".to_vec(),
        )
        .unwrap()
    }

    fn record(id: &str, seed: u8, name: &str) -> DeviceRecord {
        DeviceRecord::new(
            DeviceId::parse(id).unwrap(),
            AccountId::parse(ACCOUNT).unwrap(),
            PublicIdentity::new(KeyAlgorithm::Ed25519, vec![seed; 32]).unwrap(),
            DeviceName::new(name).unwrap(),
            Timestamp::from_secs(100),
        )
        .with_groups([GroupName::parse("eng").unwrap()])
        .with_tags([Tag::parse("office").unwrap()])
        .with_capabilities([Capability::View].into_iter().collect())
    }

    fn snapshot() -> ControlSnapshot {
        let route = RouteRecord::new(
            RouteId::parse("home-relay").unwrap(),
            DeviceId::parse(DEVICE).unwrap(),
            RouteTransport::TlcpTcp,
            Some(crate::route::RegionId::parse("cn-east").unwrap()),
            PrivacyMode::RelayOnly,
            true,
        );
        ControlSnapshot::new(
            AccountId::parse(ACCOUNT).unwrap(),
            policy(),
            [
                DeviceSnapshot::from_record(&record(DEVICE, 1, "Workstation One")),
                DeviceSnapshot::from_record(&record(DEVICE_TWO, 2, "Laptop")),
            ],
            [route],
        )
        .unwrap()
    }

    #[test]
    fn canonical_snapshot_roundtrips() {
        let snapshot = snapshot();
        let encoded = snapshot.encode().unwrap();
        let decoded = ControlSnapshot::decode(&encoded).unwrap();
        assert_eq!(decoded, snapshot);
        assert_eq!(decoded.device_count(), 2);
        assert_eq!(decoded.route_count(), 1);
        assert_eq!(decoded.encode().unwrap(), encoded);
    }

    #[test]
    fn noncanonical_order_and_fields_are_rejected() {
        let encoded = snapshot().encode().unwrap();
        let mut lines: Vec<&str> = encoded.lines().collect();
        lines.swap(3, 4);
        let reordered = format!("{}\n", lines.join("\n"));
        assert!(matches!(
            ControlSnapshot::decode(&reordered),
            Err(SnapshotError::NonCanonical)
        ));

        let bad_caps = encoded.replacen("0000000000000001", "00000000000000zz", 1);
        assert!(matches!(
            ControlSnapshot::decode(&bad_caps),
            Err(SnapshotError::InvalidField { .. })
        ));

        let unknown = encoded.replace("device ", "devicex ");
        assert!(matches!(
            ControlSnapshot::decode(&unknown),
            Err(SnapshotError::InvalidLine { .. })
        ));
    }

    #[test]
    fn mismatched_accounts_and_unknown_routes_are_rejected() {
        let foreign = DeviceRecord::new(
            DeviceId::parse(DEVICE).unwrap(),
            AccountId::parse("ff112233445566778899aabbccddeeff").unwrap(),
            PublicIdentity::new(KeyAlgorithm::Ed25519, vec![1; 32]).unwrap(),
            DeviceName::new("Foreign").unwrap(),
            Timestamp::from_secs(100),
        );
        assert!(matches!(
            ControlSnapshot::new(
                AccountId::parse(ACCOUNT).unwrap(),
                policy(),
                [DeviceSnapshot::from_record(&foreign)],
                Vec::<RouteRecord>::new()
            ),
            Err(SnapshotError::DeviceAccountMismatch { .. })
        ));

        let route = RouteRecord::new(
            RouteId::parse("direct").unwrap(),
            DeviceId::parse(DEVICE_TWO).unwrap(),
            RouteTransport::Auto,
            None,
            PrivacyMode::Standard,
            true,
        );
        assert!(matches!(
            ControlSnapshot::new(
                AccountId::parse(ACCOUNT).unwrap(),
                policy(),
                [DeviceSnapshot::from_record(&record(DEVICE, 1, "Only"))],
                [route]
            ),
            Err(SnapshotError::UnknownRouteDevice { .. })
        ));
    }

    #[test]
    fn duplicate_devices_and_identities_are_rejected() {
        let device = DeviceSnapshot::from_record(&record(DEVICE, 1, "Workstation"));
        assert!(matches!(
            ControlSnapshot::new(
                AccountId::parse(ACCOUNT).unwrap(),
                policy(),
                [device.clone(), device],
                Vec::<RouteRecord>::new()
            ),
            Err(SnapshotError::DuplicateDevice(_))
        ));

        let copy = DeviceSnapshot::from_record(&record(DEVICE_TWO, 1, "Copy"));
        assert!(matches!(
            ControlSnapshot::new(
                AccountId::parse(ACCOUNT).unwrap(),
                policy(),
                [
                    DeviceSnapshot::from_record(&record(DEVICE, 1, "Workstation")),
                    copy
                ],
                Vec::<RouteRecord>::new()
            ),
            Err(SnapshotError::DuplicateIdentity(_))
        ));
    }

    #[test]
    fn revoked_device_state_is_encoded_explicitly() {
        let mut device = record(DEVICE, 1, "Workstation");
        device = device.with_revocation(Revocation::new(
            Timestamp::from_secs(120),
            Some(RevocationReason::new("lost").unwrap()),
        ));
        let snapshot = ControlSnapshot::new(
            AccountId::parse(ACCOUNT).unwrap(),
            policy(),
            [DeviceSnapshot::from_record(&device)],
            Vec::<RouteRecord>::new(),
        )
        .unwrap();
        let encoded = snapshot.encode().unwrap();
        assert!(encoded.contains(" 120 rlost\n"));
        let decoded = ControlSnapshot::decode(&encoded).unwrap();
        assert!(
            decoded
                .device(DeviceId::parse(DEVICE).unwrap())
                .unwrap()
                .is_revoked()
        );
    }

    #[test]
    fn headers_and_bounds_are_enforced() {
        assert!(matches!(
            ControlSnapshot::decode("rustflows-control 2\n"),
            Err(SnapshotError::InvalidHeader) | Err(SnapshotError::UnsupportedVersion)
        ));
        let encoded = snapshot().encode().unwrap();
        assert!(matches!(
            ControlSnapshot::decode(&encoded.replace("rustflows-control 1", "rustflows-control 2")),
            Err(SnapshotError::UnsupportedVersion)
        ));
        assert!(matches!(
            ControlSnapshot::decode(&encoded[..encoded.len() - 1]),
            Err(SnapshotError::MissingTerminator)
        ));
    }
}
