const SENSITIVE_MARKERS: &[&[u8]] = &[
    b"PRIVATE KEY",
    b"BEGIN RSA PRIVATE KEY",
    b"BEGIN EC PRIVATE KEY",
    b"BEGIN OPENSSH PRIVATE KEY",
    b"OPENSSH PRIVATE KEY",
    b"BEGIN PGP PRIVATE KEY",
    b"ghp_",
    b"gho_",
    b"ghu_",
    b"ghs_",
    b"github_pat_",
    b"glpat-",
    b"gitee_",
    b"access_token",
    b"client_secret",
    b"authorization:",
    b"bearer ",
    b"password=",
];

pub(crate) fn contains_sensitive_marker(text: &str) -> bool {
    let haystack = text.as_bytes();
    SENSITIVE_MARKERS.iter().any(|marker| {
        haystack
            .windows(marker.len())
            .any(|window| window.eq_ignore_ascii_case(marker))
    })
}
