use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use adblock::lists::{FilterSet, ParseOptions};
use url::Url;

use crate::CoreError;

/// Default Adblock Plus filter lists fetched in the background to keep rules current.
pub const DEFAULT_FILTER_LIST_URLS: &[&str] = &[
    "https://easylist.to/easylist/easylist.txt",
    "https://easylist.to/easylist/easyprivacy.txt",
];

/// Maximum number of WebKit Content Blocking rules placed into a single JSON shard.
pub const MAX_RULES_PER_WEBKIT_SHARD: usize = 45_000;

/// Maximum number of remote filter list URLs fetched in a single refresh.
pub const MAX_FILTER_LIST_URLS: usize = 16;

/// Maximum response size accepted per remote filter list (15 MiB).
const MAX_FILTER_LIST_BYTES: u64 = 15 * 1024 * 1024;

/// Maximum HTTP redirects followed when fetching a filter list.
const MAX_FILTER_REDIRECTS: u32 = 5;

/// Timeout applied to each remote filter list fetch.
const FILTER_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Curated offline baseline Adblock Plus rules covering major ad and tracker networks.
pub const BUILTIN_BASELINE_RULES: &str = "\
||doubleclick.net^
||googlesyndication.com^
||googleadservices.com^
||google-analytics.com^
||googletagmanager.com^
||connect.facebook.net^
||facebook.com/tr^
||taboola.com^
||outbrain.com^
||scorecardresearch.com^
||criteo.com^
||criteo.net^
||amazon-adsystem.com^
||adnxs.com^
||rubiconproject.com^
||pubmatic.com^
||openx.net^
||casalemedia.com^
||hotjar.com^
||clarity.ms^
||segment.io^
||mixpanel.com^
||amplitude.com^
||quantserve.com^
||adsrvr.org^
||adservice.google.com^
||pagead2.googlesyndication.com^
||tpc.googlesyndication.com^
||ad.doubleclick.net^
||stats.g.doubleclick.net^
||analytics.tiktok.com^
||bat.bing.com^
||ads-twitter.com^
||static.ads-twitter.com^
";

/// Compiles Adblock Plus filter lines into WebKit Content Blocking JSON shards.
pub fn compile_rules_to_webkit_shards(
    lines: &[String],
    max_rules_per_shard: usize,
) -> crate::Result<Vec<String>> {
    // Debug mode is required by `adblock` so raw rule metadata is retained for content-blocking conversion.
    let mut filter_set = FilterSet::new(true);
    filter_set.add_filter_list(lines.join("\n"), ParseOptions::default());

    let (cb_rules, _unsupported) = filter_set.into_content_blocking().map_err(|()| {
        CoreError::InvalidState(
            "failed to convert adblock rules to WebKit content blocking JSON".into(),
        )
    })?;

    if cb_rules.is_empty() {
        return Ok(Vec::new());
    }

    let shard_size = max_rules_per_shard.max(1);
    let mut shards = Vec::with_capacity(cb_rules.len().div_ceil(shard_size));
    for chunk in cb_rules.chunks(shard_size) {
        let json = serde_json::to_string(chunk).map_err(|err| {
            CoreError::InvalidState(format!(
                "failed to serialize WebKit content blocking shard: {err}"
            ))
        })?;
        shards.push(json);
    }

    Ok(shards)
}

/// Loads cached WebKit JSON shards from `filter_dir`, or compiles and caches `BUILTIN_BASELINE_RULES`.
pub fn load_or_build_webkit_shards(filter_dir: &Path) -> crate::Result<Vec<String>> {
    if let Some(cached) = read_cached_shards(filter_dir)? {
        return Ok(cached);
    }

    let baseline_lines = baseline_rule_lines();
    let shards = compile_rules_to_webkit_shards(&baseline_lines, MAX_RULES_PER_WEBKIT_SHARD)?;
    persist_shards(filter_dir, &shards)?;
    Ok(shards)
}

/// Fetches HTTPS filter lists from `urls`, compiles them with the baseline rules, and updates `filter_dir`.
pub fn refresh_filter_lists(filter_dir: &Path, urls: &[String]) -> crate::Result<Vec<String>> {
    if urls.len() > MAX_FILTER_LIST_URLS {
        return Err(CoreError::InvalidState(format!(
            "too many filter list URLs ({}, max {MAX_FILTER_LIST_URLS})",
            urls.len()
        )));
    }

    let mut validated_urls = Vec::with_capacity(urls.len());
    for raw_url in urls {
        validated_urls.push(validate_https_filter_url(raw_url)?);
    }

    let agent = build_filter_http_agent();

    let mut all_lines = baseline_rule_lines();
    for url in &validated_urls {
        let body = fetch_filter_list_body(&agent, url)?;
        all_lines.extend(body.lines().map(str::to_string));
    }

    let shards = compile_rules_to_webkit_shards(&all_lines, MAX_RULES_PER_WEBKIT_SHARD)?;
    persist_shards(filter_dir, &shards)?;
    Ok(shards)
}

fn fetch_filter_list_body(agent: &ureq::Agent, initial_url: &Url) -> crate::Result<String> {
    let mut current = initial_url.clone();

    for hop in 0..=MAX_FILTER_REDIRECTS {
        let mut response = agent.get(current.as_str()).call().map_err(|err| {
            let safe_url = crate::redact::redact_uri_for_log(current.as_str(), false);
            let safe_err = crate::redact::redact_error_for_log(&err.to_string(), false);
            CoreError::InvalidState(format!(
                "failed to fetch filter list {safe_url}: {safe_err}"
            ))
        })?;

        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_FILTER_REDIRECTS {
                let safe_url = crate::redact::redact_uri_for_log(initial_url.as_str(), false);
                return Err(CoreError::InvalidState(format!(
                    "too many redirects fetching filter list {safe_url}"
                )));
            }
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    let safe_url = crate::redact::redact_uri_for_log(current.as_str(), false);
                    CoreError::InvalidState(format!(
                        "redirect response missing valid Location header for {safe_url}"
                    ))
                })?;
            current = resolve_and_validate_redirect(&current, location)?;
            continue;
        }

        return response
            .body_mut()
            .with_config()
            .limit(MAX_FILTER_LIST_BYTES)
            .read_to_string()
            .map_err(|err| {
                let safe_url = crate::redact::redact_uri_for_log(current.as_str(), false);
                let safe_err = crate::redact::redact_error_for_log(&err.to_string(), false);
                CoreError::InvalidState(format!(
                    "failed to read filter list {safe_url}: {safe_err}"
                ))
            });
    }

    let safe_url = crate::redact::redact_uri_for_log(initial_url.as_str(), false);
    Err(CoreError::InvalidState(format!(
        "too many redirects fetching filter list {safe_url}"
    )))
}

fn resolve_and_validate_redirect(current: &Url, location: &str) -> crate::Result<Url> {
    let joined = current.join(location)?;
    validate_https_filter_url(joined.as_str())
}

fn build_filter_http_agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .https_only(true)
            // Disable automatic redirects so every hop is re-validated against SSRF rules.
            .max_redirects(0)
            .timeout_global(Some(FILTER_FETCH_TIMEOUT))
            .tls_config(tls)
            .build(),
    )
}

fn baseline_rule_lines() -> Vec<String> {
    BUILTIN_BASELINE_RULES
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn validate_https_filter_url(raw_url: &str) -> crate::Result<Url> {
    let safe_url = crate::redact::redact_uri_for_log(raw_url, false);
    let parsed = Url::parse(raw_url).map_err(|err| {
        CoreError::InvalidState(format!("invalid filter list URL {safe_url}: {err}"))
    })?;
    if parsed.scheme() != "https" {
        return Err(CoreError::InvalidState(format!(
            "filter list URL must use https:// scheme: {safe_url}"
        )));
    }
    match parsed.host() {
        Some(url::Host::Domain(domain))
            if !domain.is_empty()
                && !domain.eq_ignore_ascii_case("localhost")
                && !domain.to_ascii_lowercase().ends_with(".localhost") =>
        {
            Ok(parsed)
        }
        Some(url::Host::Ipv4(ip))
            if !ip.is_loopback()
                && !ip.is_private()
                && !ip.is_link_local()
                && !ip.is_unspecified() =>
        {
            Ok(parsed)
        }
        Some(url::Host::Ipv6(ip))
            if !ip.is_loopback()
                && !ip.is_unicast_link_local()
                && !ip.is_unique_local()
                && !ip.is_unspecified() =>
        {
            Ok(parsed)
        }
        _ => Err(CoreError::InvalidState(format!(
            "filter list URL host is missing or non-public: {safe_url}"
        ))),
    }
}

fn parse_shard_index(file_name: &str) -> Option<usize> {
    let digits = file_name.strip_prefix("shard-")?.strip_suffix(".json")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<usize>().ok()
}

fn list_shard_files(filter_dir: &Path) -> crate::Result<Vec<(usize, PathBuf)>> {
    if !filter_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut indexed = Vec::new();
    for entry in fs::read_dir(filter_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(index) = parse_shard_index(name) {
            indexed.push((index, path));
        }
    }
    indexed.sort_by_key(|(index, _)| *index);
    Ok(indexed)
}

fn read_cached_shards(filter_dir: &Path) -> crate::Result<Option<Vec<String>>> {
    let files = list_shard_files(filter_dir)?;
    if files.is_empty() {
        return Ok(None);
    }

    let mut shards = Vec::with_capacity(files.len());
    for (_index, path) in files {
        let content = fs::read_to_string(&path)?;
        if !content.trim().is_empty() {
            shards.push(content);
        }
    }

    if shards.is_empty() {
        Ok(None)
    } else {
        Ok(Some(shards))
    }
}

fn persist_shards(filter_dir: &Path, shards: &[String]) -> crate::Result<()> {
    ensure_private_dir(filter_dir)?;

    for (index, shard) in shards.iter().enumerate() {
        let final_path = filter_dir.join(format!("shard-{index}.json"));
        let tmp_path = filter_dir.join(format!(".shard-{index}.json.tmp"));
        fs::write(&tmp_path, shard)?;
        set_private_file_permissions(&tmp_path)?;
        fs::rename(&tmp_path, &final_path)?;
    }

    for (index, stale_path) in list_shard_files(filter_dir)? {
        if index >= shards.len() {
            fs::remove_file(stale_path)?;
        }
    }

    Ok(())
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut created_dirs = Vec::new();
        let mut current = Some(dir);
        while let Some(candidate) = current {
            if candidate.exists() {
                break;
            }
            created_dirs.push(candidate.to_path_buf());
            current = candidate.parent().filter(|p| !p.as_os_str().is_empty());
        }

        fs::create_dir_all(dir)?;
        for created in created_dirs {
            fs::set_permissions(&created, fs::Permissions::from_mode(0o700))?;
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }

    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }

    Ok(())
}

fn set_private_file_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn compile_rules_produces_valid_webkit_json_and_shards() -> TestResult {
        let lines = vec![
            "||doubleclick.net^".to_string(),
            "||googlesyndication.com^".to_string(),
            "||google-analytics.com^".to_string(),
        ];

        let shards = compile_rules_to_webkit_shards(&lines, 2)?;
        assert!(shards.len() >= 2);

        for shard in &shards {
            let parsed: serde_json::Value = serde_json::from_str(shard)?;
            let rules = parsed
                .as_array()
                .ok_or("compiled WebKit shard must be a JSON array")?;
            assert!(!rules.is_empty());
            assert!(rules.len() <= 2);

            for rule in rules {
                let obj = rule
                    .as_object()
                    .ok_or("each WebKit content blocking rule must be a JSON object")?;
                assert!(obj.contains_key("action"));
                assert!(obj.contains_key("trigger"));
            }
        }

        let empty_shards = compile_rules_to_webkit_shards(&[], 2)?;
        assert!(empty_shards.is_empty());
        Ok(())
    }

    #[test]
    fn load_or_build_caches_baseline_and_reloads_from_disk() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let filter_dir = tmp.path().join("nested/adblock");

        let built = load_or_build_webkit_shards(&filter_dir)?;
        assert!(!built.is_empty());

        let shard0 = filter_dir.join("shard-0.json");
        assert!(shard0.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&filter_dir)?.permissions().mode();
            assert_eq!(dir_mode & 0o077, 0);
            let file_mode = fs::metadata(&shard0)?.permissions().mode();
            assert_eq!(file_mode & 0o077, 0);
        }

        let custom_shard_0 = r#"[{"trigger":{"url-filter":".*"},"action":{"type":"block"}}]"#;
        let custom_shard_2 = r#"[{"trigger":{"url-filter":"a"},"action":{"type":"block"}}]"#;
        let custom_shard_10 = r#"[{"trigger":{"url-filter":"b"},"action":{"type":"block"}}]"#;
        fs::write(&shard0, custom_shard_0)?;
        fs::write(filter_dir.join("shard-10.json"), custom_shard_10)?;
        fs::write(filter_dir.join("shard-2.json"), custom_shard_2)?;

        let reloaded = load_or_build_webkit_shards(&filter_dir)?;
        assert_eq!(
            reloaded,
            vec![custom_shard_0, custom_shard_2, custom_shard_10]
        );
        Ok(())
    }

    #[test]
    fn refresh_rejects_non_https_urls() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let filter_dir = tmp.path().join("adblock");

        let http_err = refresh_filter_lists(
            &filter_dir,
            &["http://easylist.to/easylist/easylist.txt".to_string()],
        );
        assert!(matches!(http_err, Err(CoreError::InvalidState(_))));

        let file_err = refresh_filter_lists(&filter_dir, &["file:///etc/passwd".to_string()]);
        assert!(matches!(file_err, Err(CoreError::InvalidState(_))));

        let empty_host_err = refresh_filter_lists(&filter_dir, &["https:///list.txt".to_string()]);
        assert!(empty_host_err.is_err());

        let invalid_err = refresh_filter_lists(&filter_dir, &["not a valid url".to_string()]);
        assert!(invalid_err.is_err());

        for non_public in [
            "https://localhost/list.txt",
            "https://127.0.0.1/list.txt",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.1/list.txt",
            "https://[::1]/list.txt",
        ] {
            let err = refresh_filter_lists(&filter_dir, &[non_public.to_string()]);
            assert!(
                matches!(err, Err(CoreError::InvalidState(_))),
                "expected non-public URL {non_public} to be rejected"
            );
        }

        let too_many: Vec<String> = (0..=MAX_FILTER_LIST_URLS)
            .map(|i| format!("https://easylist.to/list-{i}.txt"))
            .collect();
        let cap_err = refresh_filter_lists(&filter_dir, &too_many);
        assert!(matches!(cap_err, Err(CoreError::InvalidState(_))));

        assert!(!filter_dir.exists());
        Ok(())
    }

    #[test]
    fn baseline_rules_compile_major_ad_networks_to_block_rules() -> TestResult {
        let lines: Vec<String> = BUILTIN_BASELINE_RULES
            .lines()
            .map(ToString::to_string)
            .collect();
        let shards = compile_rules_to_webkit_shards(&lines, MAX_RULES_PER_WEBKIT_SHARD)?;
        assert_eq!(shards.len(), 1);

        let rules: Vec<serde_json::Value> = serde_json::from_str(&shards[0])?;
        assert!(rules.len() >= 25);

        let joined = &shards[0];
        for domain in ["doubleclick", "googlesyndication", "taboola", "criteo"] {
            assert!(
                joined.contains(domain),
                "expected baseline WebKit filter to include {domain}"
            );
        }
        Ok(())
    }

    #[test]
    fn filter_http_agent_uses_native_tls_without_panicking() {
        let agent = build_filter_http_agent();
        // Port 1 on loopback refuses immediately; crucially this exercises ureq's HTTPS
        // connector selection and ensures it never panics due to missing rustls feature.
        let res = agent.get("https://127.0.0.1:1/easylist.txt").call();
        assert!(res.is_err());
    }

    #[test]
    fn redirect_validation_allows_public_https_and_blocks_ssrf_targets() -> TestResult {
        let base = Url::parse("https://easylist.to/easylist/easylist.txt")?;

        let relative = resolve_and_validate_redirect(&base, "/mirror/easylist.txt")?;
        assert_eq!(relative.as_str(), "https://easylist.to/mirror/easylist.txt");

        let cross_host =
            resolve_and_validate_redirect(&base, "https://cdn.easylist.to/easylist.txt")?;
        assert_eq!(cross_host.as_str(), "https://cdn.easylist.to/easylist.txt");

        for blocked in [
            "http://easylist.to/easylist.txt",
            "https://127.0.0.1/secret",
            "https://localhost/secret",
            "https://sub.localhost/secret",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.1/internal",
            "https://[::1]/secret",
            "file:///etc/passwd",
        ] {
            let res = resolve_and_validate_redirect(&base, blocked);
            assert!(
                res.is_err(),
                "expected redirect target '{blocked}' to be blocked"
            );
        }

        Ok(())
    }

    #[test]
    fn filter_url_validation_errors_redact_sensitive_url_components() -> TestResult {
        let dir = tempfile::tempdir()?;
        let cases = [
            (
                "http://alice:s3cr3t@lists.example.com/private.txt?token=tok_999#frag",
                &["alice", "s3cr3t", "private.txt", "tok_999", "frag"][..],
            ),
            (
                "https://bob:pw_777@127.0.0.1:8443/internal/list.txt?api_key=key_888#sec",
                &["bob", "pw_777", "internal", "list.txt", "key_888", "sec"][..],
            ),
            (
                "file:///home/victim/.secret/rules.txt",
                &["victim", ".secret", "rules.txt"][..],
            ),
        ];

        for (raw, forbidden) in cases {
            let err = match refresh_filter_lists(dir.path(), &[raw.to_owned()]) {
                Ok(_) => return Err(format!("expected {raw} to be rejected").into()),
                Err(err) => err.to_string(),
            };
            for needle in forbidden {
                assert!(
                    !err.contains(needle),
                    "filter validation error leaked '{needle}': {err}"
                );
            }
        }

        Ok(())
    }
}
