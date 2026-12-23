//! Zero-extra-crate GitHub Releases update checker using native Win32 WinHTTP and ShellExecuteW.

use std::cmp::Ordering;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::Arc;
use std::thread;

use crossbeam_channel::Sender;
use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION,
    WINHTTP_QUERY_STATUS_CODE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::normalize_version_str;
use crate::platform::Win32WakeEvent;

/// Target GitHub repository (`owner/repo`) queried for the latest release.
pub const GITHUB_REPO: &str = "JMechan/wirebatt";
const LATEST_RELEASE_HOST: &str = "github.com";
const LATEST_RELEASE_PATH: &str = "/JMechan/wirebatt/releases/latest";
const MAX_LOCATION_HEADER_BYTES: u32 = 8192;

/// Parsed SemVer 2.0.0 version (accepting `MAJOR.MINOR` or `MAJOR.MINOR.PATCH` plus optional pre-release).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

fn compare_prerelease_ident(lhs: &str, rhs: &str) -> Ordering {
    let lhs_num = !lhs.is_empty() && lhs.bytes().all(|b| b.is_ascii_digit());
    let rhs_num = !rhs.is_empty() && rhs.bytes().all(|b| b.is_ascii_digit());
    match (lhs_num, rhs_num) {
        (true, true) => {
            let l_trim = lhs.trim_start_matches('0');
            let r_trim = rhs.trim_start_matches('0');
            l_trim
                .len()
                .cmp(&r_trim.len())
                .then_with(|| l_trim.cmp(r_trim))
        }
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => lhs.cmp(rhs),
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => {
                    let mut a_iter = a.split('.');
                    let mut b_iter = b.split('.');
                    loop {
                        match (a_iter.next(), b_iter.next()) {
                            (Some(ai), Some(bi)) => {
                                let ord = compare_prerelease_ident(ai, bi);
                                if ord != Ordering::Equal {
                                    return ord;
                                }
                            }
                            (None, Some(_)) => return Ordering::Less,
                            (Some(_), None) => return Ordering::Greater,
                            (None, None) => return Ordering::Equal,
                        }
                    }
                }
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn is_valid_prerelease(pre: &str) -> bool {
    !pre.is_empty()
        && pre.split('.').all(|ident| {
            !ident.is_empty()
                && ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn parse_ascii_u64(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<u64>().ok()
}

/// Parses a version string such as `"v0.2.1"`, `"0.2"`, or `"1.0.0-beta.1+build.42"`.
pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let normalized = normalize_version_str(raw);
    let without_build = normalized.split('+').next()?;
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => {
            if !is_valid_prerelease(p) {
                return None;
            }
            (c, Some(p.to_owned()))
        }
        None => (without_build, None),
    };

    let parts: Vec<&str> = core.split('.').collect();
    let (major, minor, patch) = match parts.as_slice() {
        [maj, min] => (parse_ascii_u64(maj)?, parse_ascii_u64(min)?, 0),
        [maj, min, pat] => (
            parse_ascii_u64(maj)?,
            parse_ascii_u64(min)?,
            parse_ascii_u64(pat)?,
        ),
        _ => return None,
    };

    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

/// Returns `true` when both versions parse as SemVer and `latest > current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

/// Metadata describing a newer GitHub Release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub release_url: String,
}

/// Result of a completed update check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpdateAvailable(ReleaseInfo),
    UpToDate { current_version: String },
}

/// Origin of an update check request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateCheckTrigger {
    Startup,
    Manual,
}

/// Event delivered from the background update-check thread to the UI/CLI loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheckEvent {
    pub trigger: UpdateCheckTrigger,
    pub result: Result<UpdateCheckOutcome, String>,
}

fn strip_query_and_fragment(s: &str) -> &str {
    let end = s.find(['?', '#']).unwrap_or(s.len());
    &s[..end]
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let bytes = s.as_bytes();
    let pbytes = prefix.as_bytes();
    if bytes.len() < pbytes.len() {
        return None;
    }
    if bytes[..pbytes.len()].eq_ignore_ascii_case(pbytes) {
        Some(&s[pbytes.len()..])
    } else {
        None
    }
}

fn is_safe_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
}

/// Extracts `(tag_name, canonical_release_url)` from a GitHub `/releases/latest` `Location` header.
pub fn parse_release_tag_from_location(location: &str) -> Option<(String, String)> {
    let clean = strip_query_and_fragment(location.trim());
    let abs_prefix = format!("https://github.com/{GITHUB_REPO}/releases/tag/");
    let rel_prefix = format!("/{GITHUB_REPO}/releases/tag/");
    let tag = strip_ascii_prefix_ignore_case(clean, &abs_prefix)
        .or_else(|| strip_ascii_prefix_ignore_case(clean, &rel_prefix))?;
    if !is_safe_release_tag(tag) {
        return None;
    }
    Some((
        tag.to_owned(),
        format!("https://github.com/{GITHUB_REPO}/releases/tag/{tag}"),
    ))
}

/// Returns `true` if `location` points to the repository's releases index (published when no releases exist).
pub fn is_no_releases_location(location: &str) -> bool {
    let clean = strip_query_and_fragment(location.trim()).trim_end_matches('/');
    let abs_releases = format!("https://github.com/{GITHUB_REPO}/releases");
    let rel_releases = format!("/{GITHUB_REPO}/releases");
    clean.eq_ignore_ascii_case(&abs_releases) || clean.eq_ignore_ascii_case(&rel_releases)
}

/// Evaluates an optional HTTP redirect `Location` header against `current_version`.
pub fn evaluate_latest_release_location(
    current_version: &str,
    location: Option<&str>,
) -> Result<UpdateCheckOutcome, String> {
    let current_norm = normalize_version_str(current_version).to_owned();
    let Some(loc) = location else {
        return Ok(UpdateCheckOutcome::UpToDate {
            current_version: current_norm,
        });
    };
    if is_no_releases_location(loc) {
        return Ok(UpdateCheckOutcome::UpToDate {
            current_version: current_norm,
        });
    }

    let (tag_name, release_url) = parse_release_tag_from_location(loc)
        .ok_or_else(|| format!("unrecognized release redirect location: {loc}"))?;

    let current_ver = parse_semver(&current_norm)
        .ok_or_else(|| format!("invalid current version: {current_version}"))?;
    let latest_ver = parse_semver(&tag_name)
        .ok_or_else(|| format!("invalid release tag version: {tag_name}"))?;

    if latest_ver > current_ver {
        Ok(UpdateCheckOutcome::UpdateAvailable(ReleaseInfo {
            version: normalize_version_str(&tag_name).to_owned(),
            tag_name,
            release_url,
        }))
    } else {
        Ok(UpdateCheckOutcome::UpToDate {
            current_version: current_norm,
        })
    }
}

/// Validates that a URL is safe to open externally via `ShellExecuteW`.
pub fn is_allowed_release_url(url: &str) -> bool {
    url.starts_with("https://github.com/") && !url.bytes().any(|b| b <= b' ' || b == 0x7F)
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct WinHttpHandle(*mut c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Handle was returned by a `WinHttpOpen*`/`WinHttpConnect` call and is closed once.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

fn query_status_code(request: *mut c_void) -> Result<u32, String> {
    let mut status: u32 = 0;
    let mut len = size_of::<u32>() as u32;
    let mut index: u32 = 0;
    // SAFETY: `status` is a writable `u32` buffer matching `len` and `WINHTTP_QUERY_FLAG_NUMBER`.
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast::<c_void>()),
            &mut len,
            &mut index,
        )
    }
    .map_err(|e| format!("WinHttpQueryHeaders(status) failed: {e}"))?;
    Ok(status)
}

fn query_location_header(request: *mut c_void) -> Result<String, String> {
    let mut byte_len: u32 = 0;
    let mut index: u32 = 0;
    // SAFETY: Passing `None` buffer probes required byte size for the `Location` header.
    let probe = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            None,
            &mut byte_len,
            &mut index,
        )
    };
    match probe {
        Ok(()) => return Err("empty Location header".to_owned()),
        Err(err) if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
        Err(err) => return Err(format!("WinHttpQueryHeaders(location probe) failed: {err}")),
    }

    if byte_len == 0 || byte_len > MAX_LOCATION_HEADER_BYTES {
        return Err(format!("Location header length out of bounds: {byte_len}"));
    }

    let word_len = (byte_len as usize).div_ceil(size_of::<u16>());
    let mut buf = vec![0u16; word_len];
    let mut actual_bytes = (buf.len() * size_of::<u16>()) as u32;
    index = 0;
    // SAFETY: `buf` provides `actual_bytes` writable bytes for UTF-16 header data.
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            Some(buf.as_mut_ptr().cast::<c_void>()),
            &mut actual_bytes,
            &mut index,
        )
    }
    .map_err(|e| format!("WinHttpQueryHeaders(location) failed: {e}"))?;

    let valid_words = (actual_bytes as usize) / size_of::<u16>();
    let slice = &buf[..valid_words.min(buf.len())];
    let trimmed = slice
        .iter()
        .position(|&u| u == 0)
        .map_or(slice, |nul| &slice[..nul]);
    String::from_utf16(trimmed).map_err(|e| format!("invalid UTF-16 Location header: {e}"))
}

fn fetch_latest_release_location() -> Result<Option<String>, String> {
    let agent = to_wide_nul(&format!("WireBatt/{}", crate::app_version()));
    // SAFETY: Standard WinHTTP session open with null proxy strings.
    let raw_session = unsafe {
        WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    let raw_session = if raw_session.is_null() {
        // SAFETY: Fallback to default system proxy configuration when automatic proxy open fails.
        unsafe {
            WinHttpOpen(
                PCWSTR(agent.as_ptr()),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        }
    } else {
        raw_session
    };
    if raw_session.is_null() {
        return Err("WinHttpOpen failed".to_owned());
    }
    let session = WinHttpHandle(raw_session);

    // SAFETY: Valid session handle; timeouts in milliseconds (resolve, connect, send, receive).
    unsafe { WinHttpSetTimeouts(session.0, 5_000, 5_000, 5_000, 10_000) }
        .map_err(|e| format!("WinHttpSetTimeouts failed: {e}"))?;

    let host = to_wide_nul(LATEST_RELEASE_HOST);
    // SAFETY: Valid session handle and NUL-terminated host string.
    let raw_connect = unsafe {
        WinHttpConnect(
            session.0,
            PCWSTR(host.as_ptr()),
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        )
    };
    if raw_connect.is_null() {
        return Err("WinHttpConnect failed".to_owned());
    }
    let connect = WinHttpHandle(raw_connect);

    let verb = to_wide_nul("GET");
    let path = to_wide_nul(LATEST_RELEASE_PATH);
    // SAFETY: Valid connection handle with NUL-terminated verb/path and HTTPS flag.
    let raw_request = unsafe {
        WinHttpOpenRequest(
            connect.0,
            PCWSTR(verb.as_ptr()),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    };
    if raw_request.is_null() {
        return Err("WinHttpOpenRequest failed".to_owned());
    }
    let request = WinHttpHandle(raw_request);

    let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes();
    // SAFETY: Valid request handle; `policy` holds a 32-bit redirect policy enum value.
    unsafe {
        WinHttpSetOption(
            Some(request.0.cast_const()),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&policy),
        )
    }
    .map_err(|e| format!("WinHttpSetOption(redirect policy) failed: {e}"))?;

    // SAFETY: Valid request handle; GET request with no extra headers or body.
    unsafe { WinHttpSendRequest(request.0, None, None, 0, 0, 0) }
        .map_err(|e| format!("WinHttpSendRequest failed: {e}"))?;

    // SAFETY: Valid request handle after `WinHttpSendRequest`.
    unsafe { WinHttpReceiveResponse(request.0, ptr::null_mut()) }
        .map_err(|e| format!("WinHttpReceiveResponse failed: {e}"))?;

    let status = query_status_code(request.0)?;
    match status {
        301 | 302 | 303 | 307 | 308 => query_location_header(request.0).map(Some),
        404 => Ok(None),
        other => Err(format!("unexpected HTTP status {other}")),
    }
}

/// Checks GitHub Releases for a newer version than `current_version`.
pub fn check_for_updates(current_version: &str) -> Result<UpdateCheckOutcome, String> {
    let location = fetch_latest_release_location()?;
    evaluate_latest_release_location(current_version, location.as_deref())
}

/// Spawns a lightweight background thread to check for updates and optionally wake the UI loop.
pub fn spawn_update_check(
    trigger: UpdateCheckTrigger,
    tx: Sender<UpdateCheckEvent>,
    wake: Option<Arc<Win32WakeEvent>>,
) {
    let tx_err = tx.clone();
    let wake_err = wake.clone();
    let spawn_res = thread::Builder::new()
        .name("wirebatt-update-check".to_owned())
        .stack_size(256 * 1024)
        .spawn(move || {
            let result = check_for_updates(crate::app_version());
            let _ = tx.send(UpdateCheckEvent { trigger, result });
            if let Some(ev) = wake {
                ev.signal();
            }
        });

    if let Err(err) = spawn_res {
        let _ = tx_err.send(UpdateCheckEvent {
            trigger,
            result: Err(format!("failed to spawn update check thread: {err}")),
        });
        if let Some(ev) = wake_err {
            ev.signal();
        }
    }
}

/// Opens a validated GitHub release URL in the user's default browser.
pub fn open_release_url(url: &str) -> Result<(), String> {
    if !is_allowed_release_url(url) {
        return Err(format!("refusing to open disallowed URL: {url}"));
    }
    let op = to_wide_nul("open");
    let target = to_wide_nul(url);
    // SAFETY: Standard Win32 shell open with NUL-terminated UTF-16 operation and URL strings.
    let res = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as isize) > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW failed with code {}", res.0 as isize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_orders_semver_versions() {
        assert_eq!(
            parse_semver("v0.2.1"),
            Some(SemVer {
                major: 0,
                minor: 2,
                patch: 1,
                pre: None,
            })
        );
        assert_eq!(
            parse_semver("V1.2+build.9"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 0,
                pre: None,
            })
        );
        assert_eq!(
            parse_semver("1.0.0-alpha.1"),
            Some(SemVer {
                major: 1,
                minor: 0,
                patch: 0,
                pre: Some("alpha.1".to_owned()),
            })
        );

        assert!(parse_semver("").is_none());
        assert!(parse_semver("v").is_none());
        assert!(parse_semver("1").is_none());
        assert!(parse_semver("1.2.3.4").is_none());
        assert!(parse_semver("1.2.3-").is_none());
        assert!(parse_semver("1.2.3-alpha..1").is_none());
        assert!(parse_semver("1.2.x").is_none());

        assert!(is_newer_version("0.2.1", "v0.2.2"));
        assert!(is_newer_version("0.2.1", "0.10.0"));
        assert!(!is_newer_version("0.10.0", "0.2.1"));
        assert!(!is_newer_version("0.2.1", "v0.2.1"));
        assert!(is_newer_version("1.0.0-alpha.2", "1.0.0-alpha.10"));
        assert!(is_newer_version("1.0.0-beta.1", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "1.0.0-rc.1"));
        assert!(is_newer_version("1.0.0-1", "1.0.0-alpha"));
        assert!(!is_newer_version("1.0.0+1", "1.0.0+2"));
    }

    #[test]
    fn parses_release_tags_and_rejects_unsafe_locations() {
        assert_eq!(
            parse_release_tag_from_location(
                "https://github.com/JMechan/wirebatt/releases/tag/v0.3.0"
            ),
            Some((
                "v0.3.0".to_owned(),
                "https://github.com/JMechan/wirebatt/releases/tag/v0.3.0".to_owned()
            ))
        );
        assert_eq!(
            parse_release_tag_from_location(
                "/JMechan/wirebatt/releases/tag/v0.3.0-rc.1?ref=latest#top"
            ),
            Some((
                "v0.3.0-rc.1".to_owned(),
                "https://github.com/JMechan/wirebatt/releases/tag/v0.3.0-rc.1".to_owned()
            ))
        );
        assert_eq!(
            parse_release_tag_from_location(
                "https://GITHUB.COM/jmechan/wirebatt/releases/tag/v1.0.0"
            ),
            Some((
                "v1.0.0".to_owned(),
                "https://github.com/JMechan/wirebatt/releases/tag/v1.0.0".to_owned()
            ))
        );

        assert!(parse_release_tag_from_location(
            "http://github.com/JMechan/wirebatt/releases/tag/v0.3.0"
        )
        .is_none());
        assert!(parse_release_tag_from_location(
            "https://evil.example/JMechan/wirebatt/releases/tag/v0.3.0"
        )
        .is_none());
        assert!(parse_release_tag_from_location(
            "https://github.com/JMechan/wirebatt/releases/tag/"
        )
        .is_none());
        assert!(parse_release_tag_from_location(
            "https://github.com/JMechan/wirebatt/releases/tag/v0.3.0/extra"
        )
        .is_none());
        assert!(parse_release_tag_from_location(
            "https://github.com/JMechan/wirebatt/releases/tag/v0.3.0<script>"
        )
        .is_none());

        assert!(is_no_releases_location(
            "https://github.com/JMechan/wirebatt/releases"
        ));
        assert!(is_no_releases_location("/JMechan/wirebatt/releases/"));
        assert!(!is_no_releases_location(
            "https://github.com/JMechan/wirebatt/releases/tag/v0.2.1"
        ));
    }

    #[test]
    fn evaluates_latest_release_locations_accurately() {
        assert_eq!(
            evaluate_latest_release_location("0.2.1", None),
            Ok(UpdateCheckOutcome::UpToDate {
                current_version: "0.2.1".to_owned()
            })
        );
        assert_eq!(
            evaluate_latest_release_location(
                "0.2.1",
                Some("https://github.com/JMechan/wirebatt/releases")
            ),
            Ok(UpdateCheckOutcome::UpToDate {
                current_version: "0.2.1".to_owned()
            })
        );
        assert_eq!(
            evaluate_latest_release_location(
                "0.2.1",
                Some("https://github.com/JMechan/wirebatt/releases/tag/v0.2.1")
            ),
            Ok(UpdateCheckOutcome::UpToDate {
                current_version: "0.2.1".to_owned()
            })
        );
        assert_eq!(
            evaluate_latest_release_location(
                "v0.2.1",
                Some("https://github.com/JMechan/wirebatt/releases/tag/v0.3.0")
            ),
            Ok(UpdateCheckOutcome::UpdateAvailable(ReleaseInfo {
                version: "0.3.0".to_owned(),
                tag_name: "v0.3.0".to_owned(),
                release_url: "https://github.com/JMechan/wirebatt/releases/tag/v0.3.0".to_owned(),
            }))
        );
        assert!(evaluate_latest_release_location(
            "0.2.1",
            Some("https://github.com/other/repo/releases/tag/v9.9.9")
        )
        .is_err());
        assert!(evaluate_latest_release_location(
            "0.2.1",
            Some("https://github.com/JMechan/wirebatt/releases/tag/nightly")
        )
        .is_err());
    }

    #[test]
    fn validates_allowed_release_urls() {
        assert!(is_allowed_release_url(
            "https://github.com/JMechan/wirebatt/releases/tag/v0.3.0"
        ));
        assert!(!is_allowed_release_url(
            "http://github.com/JMechan/wirebatt/releases/tag/v0.3.0"
        ));
        assert!(!is_allowed_release_url(
            "https://example.com/JMechan/wirebatt/releases/tag/v0.3.0"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/JMechan/wirebatt/releases/tag/v0.3.0\n"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/JMechan/wirebatt/releases/tag/v0.3.0\0"
        ));
        assert!(!is_allowed_release_url("javascript:alert(1)"));
    }
}
