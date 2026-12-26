use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use adblock::lists::{FilterSet, ParseOptions};
use url::Url;

use crate::CoreError;

static ADBLOCK_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const ACTIVE_GENERATION_FILE: &str = "active-generation";

/// Default Adblock Plus filter lists fetched in the background to keep rules current.
pub const DEFAULT_FILTER_LIST_URLS: &[&str] = &[
    "https://easylist.to/easylist/easylist.txt",
    "https://easylist.to/easylist/easyprivacy.txt",
];

/// Maximum number of WebKit Content Blocking rules placed into a single JSON shard.
pub const MAX_RULES_PER_WEBKIT_SHARD: usize = 45_000;

/// Maximum number of WebKit Content Blocking JSON shards permitted in a single generation.
pub const MAX_ADBLOCK_SHARDS: usize = 32;

/// Maximum number of remote filter list URLs fetched in a single refresh.
pub const MAX_FILTER_LIST_URLS: usize = 16;

/// Maximum response size accepted per remote filter list (15 MiB).
const MAX_FILTER_LIST_BYTES: u64 = 15 * 1024 * 1024;

/// Maximum combined response size across all filter lists in one refresh (32 MiB).
const MAX_TOTAL_FILTER_BYTES: u64 = 32 * 1024 * 1024;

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
    let shard_count = cb_rules.len().div_ceil(shard_size);
    if shard_count > MAX_ADBLOCK_SHARDS {
        return Err(CoreError::InvalidState(format!(
            "adblock filter set exceeds maximum shard limit ({MAX_ADBLOCK_SHARDS})"
        )));
    }
    let mut shards = Vec::with_capacity(shard_count);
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
    let mut remaining_budget = MAX_TOTAL_FILTER_BYTES;
    for url in &validated_urls {
        let per_list_limit = remaining_budget.min(MAX_FILTER_LIST_BYTES);
        if per_list_limit == 0 {
            return Err(CoreError::InvalidState(
                "remote filter lists exceeded combined size budget".into(),
            ));
        }
        let body = fetch_filter_list_body(&agent, url, per_list_limit)?;
        remaining_budget = remaining_budget.saturating_sub(body.len() as u64);
        all_lines.extend(body.lines().map(str::to_string));
    }

    let shards = compile_rules_to_webkit_shards(&all_lines, MAX_RULES_PER_WEBKIT_SHARD)?;
    persist_shards(filter_dir, &shards)?;
    Ok(shards)
}

fn fetch_filter_list_body(
    agent: &ureq::Agent,
    initial_url: &Url,
    max_bytes: u64,
) -> crate::Result<String> {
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

        if !(200..300).contains(&status) {
            let safe_url = crate::redact::redact_uri_for_log(current.as_str(), false);
            return Err(CoreError::InvalidState(format!(
                "filter list {safe_url} returned HTTP status {status}"
            )));
        }

        return response
            .body_mut()
            .with_config()
            .limit(max_bytes)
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

fn is_public_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    let is_cgnat = o[0] == 100 && (64..=127).contains(&o[1]);
    let is_benchmarking = o[0] == 198 && (18..=19).contains(&o[1]);
    let is_ietf_protocol = o[0] == 192 && o[1] == 0 && o[2] == 0;
    let is_documentation = (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113);
    let is_reserved = o[0] >= 240;

    !ip.is_loopback()
        && !ip.is_private()
        && !ip.is_link_local()
        && !ip.is_unspecified()
        && !ip.is_broadcast()
        && !ip.is_multicast()
        && !is_cgnat
        && !is_benchmarking
        && !is_ietf_protocol
        && !is_documentation
        && !is_reserved
}

fn is_public_ipv6(ip: std::net::Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    let segs = ip.segments();
    let is_documentation = segs[0] == 0x2001 && segs[1] == 0x0db8;
    let is_discard = segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0;
    !ip.is_loopback()
        && !ip.is_unicast_link_local()
        && !ip.is_unique_local()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !is_documentation
        && !is_discard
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
        Some(url::Host::Domain(domain)) => {
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            if normalized.is_empty()
                || normalized == "localhost"
                || normalized.ends_with(".localhost")
            {
                return Err(CoreError::InvalidState(format!(
                    "filter list URL host is missing or non-public: {safe_url}"
                )));
            }
            Ok(parsed)
        }
        Some(url::Host::Ipv4(ip)) if is_public_ipv4(ip) => Ok(parsed),
        Some(url::Host::Ipv6(ip)) if is_public_ipv6(ip) => Ok(parsed),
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

fn parse_generation_manifest(raw: &str) -> Option<(u64, usize)> {
    let mut parts = raw.split_whitespace();
    let gen_id = parts.next()?.parse::<u64>().ok()?;
    let shard_count = parts.next()?.parse::<usize>().ok()?;
    if parts.next().is_some() || gen_id == 0 || shard_count == 0 || shard_count > MAX_ADBLOCK_SHARDS
    {
        return None;
    }
    Some((gen_id, shard_count))
}

fn read_active_generation(filter_dir: &Path) -> Option<(u64, usize)> {
    let raw = fs::read_to_string(filter_dir.join(ACTIVE_GENERATION_FILE)).ok()?;
    parse_generation_manifest(&raw)
}

fn generation_dir(filter_dir: &Path, gen_id: u64) -> PathBuf {
    filter_dir.join(format!("gen-{gen_id}"))
}

fn parse_generation_dir_id(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("gen-")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()
}

fn prune_inactive_generations(filter_dir: &Path, keep_gen: u64) {
    let Ok(entries) = fs::read_dir(filter_dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(gen_id) = parse_generation_dir_id(name) {
            if gen_id != keep_gen && path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            }
        } else if parse_shard_index(name).is_some() && path.is_file() {
            // Clean up legacy flat shard files once a versioned generation is active.
            let _ = fs::remove_file(&path);
        }
    }
}

fn read_cached_shards(filter_dir: &Path) -> crate::Result<Option<Vec<String>>> {
    if !filter_dir.is_dir() {
        return Ok(None);
    }

    if let Some((gen_id, expected_count)) = read_active_generation(filter_dir) {
        let dir = generation_dir(filter_dir, gen_id);
        let mut shards = Vec::with_capacity(expected_count);
        let mut complete = true;
        for index in 0..expected_count {
            let path = dir.join(format!("shard-{index}.json"));
            match fs::read_to_string(&path) {
                Ok(content) if !content.trim().is_empty() => shards.push(content),
                _ => {
                    complete = false;
                    break;
                }
            }
        }
        if complete && shards.len() == expected_count {
            return Ok(Some(shards));
        }
        return Ok(None);
    }

    // Legacy flat shard fallback for profiles created before generation manifests.
    let files = list_shard_files(filter_dir)?;
    if files.is_empty() || files.len() > MAX_ADBLOCK_SHARDS {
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
    if shards.is_empty() {
        return Err(CoreError::InvalidState(
            "cannot persist empty adblock shard generation".into(),
        ));
    }
    if shards.len() > MAX_ADBLOCK_SHARDS {
        return Err(CoreError::InvalidState(format!(
            "adblock shard generation exceeds maximum shard limit ({MAX_ADBLOCK_SHARDS})"
        )));
    }

    ensure_private_dir(filter_dir)?;
    let next_gen = read_active_generation(filter_dir)
        .map_or(1, |(current, _)| current.saturating_add(1).max(1));
    let next_dir = generation_dir(filter_dir, next_gen);
    if next_dir.exists() {
        let _ = fs::remove_dir_all(&next_dir);
    }
    ensure_private_dir(&next_dir)?;

    let stage_res = (|| -> std::io::Result<()> {
        for (index, shard) in shards.iter().enumerate() {
            let final_path = next_dir.join(format!("shard-{index}.json"));
            write_private_atomic(&final_path, shard.as_bytes())?;
        }
        Ok(())
    })();

    if let Err(err) = stage_res {
        let _ = fs::remove_dir_all(&next_dir);
        return Err(err.into());
    }

    let manifest = format!("{next_gen} {}\n", shards.len());
    if let Err(err) = write_private_atomic(
        &filter_dir.join(ACTIVE_GENERATION_FILE),
        manifest.as_bytes(),
    ) {
        let _ = fs::remove_dir_all(&next_dir);
        return Err(err.into());
    }

    prune_inactive_generations(filter_dir, next_gen);
    Ok(())
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("shard");
    let pid = std::process::id();

    let mut opened = None;
    for _ in 0..64 {
        let seq = ADBLOCK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{base}.{pid}.{seq}.tmp"));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp_path) {
            Ok(file) => {
                opened = Some((file, tmp_path));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    let Some((mut file, tmp_path)) = opened else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "unable to allocate temporary adblock cache file",
        ));
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = set_private_file_permissions(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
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

        let manifest = filter_dir.join(ACTIVE_GENERATION_FILE);
        let gen1_dir = generation_dir(&filter_dir, 1);
        let shard0 = gen1_dir.join("shard-0.json");
        assert!(manifest.exists());
        assert!(shard0.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&filter_dir)?.permissions().mode();
            assert_eq!(dir_mode & 0o077, 0);
            let gen_mode = fs::metadata(&gen1_dir)?.permissions().mode();
            assert_eq!(gen_mode & 0o077, 0);
            let file_mode = fs::metadata(&shard0)?.permissions().mode();
            assert_eq!(file_mode & 0o077, 0);
            let manifest_mode = fs::metadata(&manifest)?.permissions().mode();
            assert_eq!(manifest_mode & 0o077, 0);
        }

        let custom_shards = vec![
            r#"[{"trigger":{"url-filter":".*"},"action":{"type":"block"}}]"#.to_owned(),
            r#"[{"trigger":{"url-filter":"a"},"action":{"type":"block"}}]"#.to_owned(),
            r#"[{"trigger":{"url-filter":"b"},"action":{"type":"block"}}]"#.to_owned(),
        ];
        persist_shards(&filter_dir, &custom_shards)?;

        let reloaded = load_or_build_webkit_shards(&filter_dir)?;
        assert_eq!(reloaded, custom_shards);

        // Legacy flat `shard-*.json` cache without `active-generation` still loads in numeric order.
        let legacy_dir = tmp.path().join("legacy");
        fs::create_dir_all(&legacy_dir)?;
        fs::write(legacy_dir.join("shard-0.json"), &custom_shards[0])?;
        fs::write(legacy_dir.join("shard-10.json"), &custom_shards[2])?;
        fs::write(legacy_dir.join("shard-2.json"), &custom_shards[1])?;
        assert_eq!(load_or_build_webkit_shards(&legacy_dir)?, custom_shards);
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

    #[test]
    fn persist_shards_uses_atomic_generations_and_recovers_from_interrupted_updates() -> TestResult
    {
        let dir = tempfile::tempdir()?;
        let gen1 = vec![
            "[{\"gen\":1,\"idx\":0}]".to_owned(),
            "[{\"gen\":1,\"idx\":1}]".to_owned(),
        ];
        persist_shards(dir.path(), &gen1)?;

        assert_eq!(read_active_generation(dir.path()), Some((1, 2)));
        assert_eq!(read_cached_shards(dir.path())?, Some(gen1.clone()));

        // Simulate an interrupted update that partially wrote gen-2 before crashing
        // without flipping `active-generation`.
        let orphan_dir = generation_dir(dir.path(), 2);
        fs::create_dir_all(&orphan_dir)?;
        fs::write(orphan_dir.join("shard-0.json"), "[{\"partial\":true}]")?;

        // Reading must still serve complete gen-1 without deleting the staged/orphan gen-2 dir
        // (only the writer prunes inactive generations after flipping `active-generation`).
        assert_eq!(read_cached_shards(dir.path())?, Some(gen1));
        assert!(orphan_dir.exists());

        // Persisting a new complete generation replaces gen-2 cleanly and prunes gen-1.
        let gen2 = vec!["[{\"gen\":2,\"idx\":0}]".to_owned()];
        persist_shards(dir.path(), &gen2)?;
        assert_eq!(read_active_generation(dir.path()), Some((2, 1)));
        assert_eq!(read_cached_shards(dir.path())?, Some(gen2));
        assert!(!generation_dir(dir.path(), 1).exists());
        Ok(())
    }

    #[test]
    fn shard_limit_enforces_32_allows_rejects_33_and_rejects_excessive_manifest_count() -> TestResult
    {
        assert_eq!(parse_generation_manifest("1 32\n"), Some((1, 32)));
        assert_eq!(parse_generation_manifest("1 33\n"), None);
        assert_eq!(parse_generation_manifest("1 999999999\n"), None);

        let dir = tempfile::tempdir()?;
        let gen1: Vec<String> = (0..MAX_ADBLOCK_SHARDS)
            .map(|i| format!("[{{\"gen\":1,\"idx\":{i}}}]"))
            .collect();
        persist_shards(dir.path(), &gen1)?;
        assert_eq!(read_active_generation(dir.path()), Some((1, 32)));
        assert_eq!(read_cached_shards(dir.path())?, Some(gen1.clone()));

        let oversized: Vec<String> = (0..=MAX_ADBLOCK_SHARDS)
            .map(|i| format!("[{{\"gen\":2,\"idx\":{i}}}]"))
            .collect();
        assert!(persist_shards(dir.path(), &oversized).is_err());
        assert_eq!(read_active_generation(dir.path()), Some((1, 32)));
        assert_eq!(read_cached_shards(dir.path())?, Some(gen1));
        assert!(!generation_dir(dir.path(), 2).exists());

        // Excessive count in manifest must be rejected before allocation.
        let corrupt_dir = tempfile::tempdir()?;
        fs::write(
            corrupt_dir.path().join(ACTIVE_GENERATION_FILE),
            "9 999999999\n",
        )?;
        assert_eq!(read_active_generation(corrupt_dir.path()), None);
        assert_eq!(read_cached_shards(corrupt_dir.path())?, None);
        Ok(())
    }

    #[test]
    fn validate_https_filter_url_blocks_extended_ssrf_targets() {
        let blocked = [
            "https://localhost./rules.txt",
            "https://sub.localhost./rules.txt",
            "https://[::ffff:127.0.0.1]/rules.txt",
            "https://[::ffff:10.0.0.1]/rules.txt",
            "https://100.64.0.1/rules.txt",
            "https://198.18.0.1/rules.txt",
            "https://192.0.2.1/rules.txt",
            "https://198.51.100.1/rules.txt",
            "https://203.0.113.1/rules.txt",
            "https://224.0.0.1/rules.txt",
            "https://240.0.0.1/rules.txt",
            "https://255.255.255.255/rules.txt",
            "https://[2001:db8::1]/rules.txt",
            "https://[ff02::1]/rules.txt",
            "https://[100::1]/rules.txt",
        ];
        for url in blocked {
            assert!(
                validate_https_filter_url(url).is_err(),
                "expected SSRF target to be rejected: {url}"
            );
        }

        let allowed = [
            "https://easylist.to/easylist/easylist.txt",
            "https://1.1.1.1/rules.txt",
            "https://[2606:4700:4700::1111]/rules.txt",
        ];
        for url in allowed {
            assert!(
                validate_https_filter_url(url).is_ok(),
                "expected public HTTPS target to be allowed: {url}"
            );
        }
    }
}
