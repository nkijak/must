use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn is_valid_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {
            chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        }
        _ => false,
    }
}

/// Parse a target string as a `<scheme>://<resource>` plugin URI.
/// Returns `None` for plain file or phony targets.
pub fn parse_plugin_uri(target: &str) -> Option<(&str, &str)> {
    let (scheme, resource) = target.split_once("://")?;
    if resource.is_empty() || !is_valid_scheme(scheme) {
        return None;
    }

    Some((scheme, resource))
}

fn config_plugins_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|base| base.join("must").join("plugins"))
}

fn plugin_search_dirs(
    cwd: &Path,
    config_plugins_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut dirs = vec![cwd.join(".must").join("plugins")];
    if let Some(dir) = config_plugins_dir {
        dirs.push(dir.to_path_buf());
    }
    if let Some(paths) = path_env {
        dirs.extend(std::env::split_paths(paths));
    }
    dirs
}

/// Resolve the plugin executable `must-<scheme>` in priority order:
/// 1. `<cwd>/.must/plugins/must-<scheme>`
/// 2. `$XDG_CONFIG_HOME/must/plugins/must-<scheme>` (or `$HOME/.config/must/plugins/must-<scheme>`)
/// 3. Directories listed in `$PATH`
pub fn find_plugin(scheme: &str, cwd: &Path) -> Option<PathBuf> {
    let cfg = config_plugins_dir();
    let path_env = std::env::var_os("PATH");
    find_plugin_in(scheme, cwd, cfg.as_deref(), path_env.as_deref())
}

pub fn find_plugin_in(
    scheme: &str,
    cwd: &Path,
    config_plugins_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    let bin_name = format!("must-{}{}", scheme, std::env::consts::EXE_SUFFIX);

    for dir in plugin_search_dirs(cwd, config_plugins_dir, path_env) {
        let candidate = dir.join(&bin_name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }

    None
}

/// Where a plugin scan looked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginLocation {
    Dir(PathBuf),
    Path,
}

/// Result of scanning a plugin search location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDirScan {
    pub location: PluginLocation,
    /// Executable `must-<scheme>` plugins found in this location, sorted by scheme.
    pub plugins: Vec<(String, PathBuf)>,
}

fn scan_dir_into(dir: &Path, found: &mut BTreeMap<String, PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("must-") else {
            continue;
        };
        let Some(scheme) = rest.strip_suffix(std::env::consts::EXE_SUFFIX) else {
            continue;
        };
        if !is_valid_scheme(scheme) {
            continue;
        }
        let path = entry.path();
        if is_executable(&path) {
            found.entry(scheme.to_string()).or_insert(path);
        }
    }
}

/// Scan every plugin search location in priority order, grouping all `PATH`
/// directories into a single `PluginLocation::Path` entry.
pub fn scan_plugin_dirs(cwd: &Path) -> Vec<PluginDirScan> {
    let cfg = config_plugins_dir();
    let path_env = std::env::var_os("PATH");
    scan_plugin_dirs_in(cwd, cfg.as_deref(), path_env.as_deref())
}

pub fn scan_plugin_dirs_in(
    cwd: &Path,
    config_plugins_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Vec<PluginDirScan> {
    let mut scans = Vec::new();

    let local_dir = cwd.join(".must").join("plugins");
    let mut local_found = BTreeMap::new();
    scan_dir_into(&local_dir, &mut local_found);
    scans.push(PluginDirScan {
        location: PluginLocation::Dir(local_dir),
        plugins: local_found.into_iter().collect(),
    });

    if let Some(dir) = config_plugins_dir {
        let mut cfg_found = BTreeMap::new();
        scan_dir_into(dir, &mut cfg_found);
        scans.push(PluginDirScan {
            location: PluginLocation::Dir(dir.to_path_buf()),
            plugins: cfg_found.into_iter().collect(),
        });
    }

    let mut path_found = BTreeMap::new();
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            scan_dir_into(&dir, &mut path_found);
        }
    }
    scans.push(PluginDirScan {
        location: PluginLocation::Path,
        plugins: path_found.into_iter().collect(),
    });

    scans
}

/// Discover all executable `must-<scheme>` plugins visible across the search directories.
/// When the same scheme exists in multiple directories, the highest-priority path wins.
#[cfg(test)]
pub fn list_plugins_in(
    cwd: &Path,
    config_plugins_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> BTreeMap<String, PathBuf> {
    let mut plugins = BTreeMap::new();
    for scan in scan_plugin_dirs_in(cwd, config_plugins_dir, path_env) {
        for (scheme, path) in scan.plugins {
            plugins.entry(scheme).or_insert(path);
        }
    }
    plugins
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Resolve a target's timestamp via its plugin (for `scheme://resource`) or the filesystem.
/// Returns `Ok(None)` when the resource does not exist.
pub fn resolve_timestamp(target: &str, cwd: &Path) -> Result<Option<SystemTime>, String> {
    if let Some((scheme, resource)) = parse_plugin_uri(target) {
        let plugin = find_plugin(scheme, cwd).ok_or_else(|| {
            format!(
                "Plugin for scheme '{}' not found (looked for 'must-{}' in .must/plugins, ~/.config/must/plugins, and PATH)",
                scheme, scheme
            )
        })?;
        query_plugin_at(&plugin, scheme, resource, cwd)
    } else {
        let path = Path::new(target);
        let full_path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        path_timestamp(&full_path)
    }
}

/// Invoke a plugin executable with `<scheme> <resource>` and parse its timestamp output.
/// Contract:
/// - Exit 0 + timestamp on stdout -> `Ok(Some(time))`
/// - Exit 0 + empty stdout        -> `Ok(None)` (missing)
/// - Non-zero exit                -> `Err(...)` (real error, surfaced to caller)
pub fn query_plugin_at(
    plugin_path: &Path,
    scheme: &str,
    resource: &str,
    cwd: &Path,
) -> Result<Option<SystemTime>, String> {
    let output = Command::new(plugin_path)
        .arg(scheme)
        .arg(resource)
        .current_dir(cwd)
        .output()
        .map_err(|e| {
            format!(
                "Failed to execute plugin '{}' for '{}://{}': {}",
                plugin_path.display(),
                scheme,
                resource,
                e
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        let detail = if stderr.is_empty() {
            format!("exit code {}", output.status.code().unwrap_or(-1))
        } else {
            format!(
                "exit code {}: {}",
                output.status.code().unwrap_or(-1),
                stderr
            )
        };
        return Err(format!(
            "Plugin '{}' failed for '{}://{}' ({})",
            plugin_path.display(),
            scheme,
            resource,
            detail
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    parse_timestamp(trimmed).map(Some).map_err(|e| {
        format!(
            "Plugin '{}' returned invalid timestamp '{}' for '{}://{}': {}",
            plugin_path.display(),
            trimmed,
            scheme,
            resource,
            e
        )
    })
}

/// Return the modification time of a file, or for a directory the newest modification time
/// of any file inside it (falling back to the directory's own mtime if empty).
pub fn path_timestamp(path: &Path) -> Result<Option<SystemTime>, String> {
    let metadata = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "Failed to read metadata for '{}': {}",
                path.display(),
                e
            ))
        }
    };

    if metadata.is_dir() {
        let dir_mtime = metadata
            .modified()
            .map_err(|e| format!("Failed to read mtime for '{}': {}", path.display(), e))?;
        let mut newest: Option<SystemTime> = None;
        collect_newest_mtime(path, &mut newest)?;
        Ok(Some(newest.unwrap_or(dir_mtime)))
    } else {
        let mtime = metadata
            .modified()
            .map_err(|e| format!("Failed to read mtime for '{}': {}", path.display(), e))?;
        Ok(Some(mtime))
    }
}

fn collect_newest_mtime(dir: &Path, newest: &mut Option<SystemTime>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("Failed to read directory '{}': {}", dir.display(), e))?;

    for entry in entries {
        let entry = entry
            .map_err(|e| format!("Failed to read entry in '{}': {}", dir.display(), e))?;
        let path = entry.path();
        let metadata = fs::metadata(&path)
            .map_err(|e| format!("Failed to read metadata for '{}': {}", path.display(), e))?;
        if metadata.is_dir() {
            collect_newest_mtime(&path, newest)?;
        } else {
            let mtime = metadata
                .modified()
                .map_err(|e| format!("Failed to read mtime for '{}': {}", path.display(), e))?;
            *newest = Some(match *newest {
                Some(current) if current >= mtime => current,
                _ => mtime,
            });
        }
    }

    Ok(())
}

/// Parse a timestamp string as either Unix epoch seconds (integer or decimal)
/// or RFC 3339 (`YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)`).
pub fn parse_timestamp(input: &str) -> Result<SystemTime, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("timestamp is empty".into());
    }

    if s.contains('T') || s.contains('t') {
        parse_rfc3339(s)
    } else {
        parse_unix_timestamp(s)
    }
}

fn parse_unix_timestamp(s: &str) -> Result<SystemTime, String> {
    let (negative, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };

    let (secs_str, frac_str) = match rest.split_once('.') {
        Some((sec, frac)) => (sec, frac),
        None => (rest, ""),
    };

    if secs_str.is_empty() || !secs_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid Unix timestamp '{}'", s));
    }

    let secs: u64 = secs_str
        .parse()
        .map_err(|_| format!("Unix timestamp seconds out of range: '{}'", s))?;
    let nanos = parse_fractional_nanos(frac_str)?;
    let dur = Duration::new(secs, nanos);

    if negative {
        UNIX_EPOCH
            .checked_sub(dur)
            .ok_or_else(|| format!("timestamp out of range: '{}'", s))
    } else {
        UNIX_EPOCH
            .checked_add(dur)
            .ok_or_else(|| format!("timestamp out of range: '{}'", s))
    }
}

fn parse_rfc3339(s: &str) -> Result<SystemTime, String> {
    let (date_part, time_and_tz) = s
        .split_once('T')
        .or_else(|| s.split_once('t'))
        .ok_or_else(|| format!("invalid RFC 3339 timestamp '{}'", s))?;

    let mut date_iter = date_part.split('-');
    let year: i64 = parse_fixed_int(date_iter.next(), 4, "year", s)?;
    let month: u32 = parse_fixed_int(date_iter.next(), 2, "month", s)?;
    let day: u32 = parse_fixed_int(date_iter.next(), 2, "day", s)?;
    if date_iter.next().is_some() {
        return Err(format!("invalid RFC 3339 date '{}'", date_part));
    }
    if !(1..=12).contains(&month) {
        return Err(format!("invalid month {} in '{}'", month, s));
    }
    let max_day = days_in_month(year, month);
    if !(1..=max_day).contains(&day) {
        return Err(format!("invalid day {} in '{}'", day, s));
    }

    let (time_part, tz_offset_secs) = split_timezone(time_and_tz, s)?;
    let (hms_part, frac_str) = match time_part.split_once('.') {
        Some((hms, frac)) => (hms, frac),
        None => (time_part, ""),
    };

    let mut hms_iter = hms_part.split(':');
    let hour: i64 = parse_fixed_int(hms_iter.next(), 2, "hour", s)?;
    let minute: i64 = parse_fixed_int(hms_iter.next(), 2, "minute", s)?;
    let second: i64 = parse_fixed_int(hms_iter.next(), 2, "second", s)?;
    if hms_iter.next().is_some() {
        return Err(format!("invalid RFC 3339 time '{}'", hms_part));
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return Err(format!("time component out of range in '{}'", s));
    }

    let nanos = parse_fractional_nanos(frac_str)?;
    let days = days_from_civil(year, month, day);
    let local_secs = days
        .checked_mul(86_400)
        .and_then(|v| v.checked_add(hour * 3_600 + minute * 60 + second))
        .ok_or_else(|| format!("timestamp out of range: '{}'", s))?;
    let utc_secs = local_secs
        .checked_sub(tz_offset_secs)
        .ok_or_else(|| format!("timestamp out of range: '{}'", s))?;

    if utc_secs >= 0 {
        UNIX_EPOCH
            .checked_add(Duration::new(utc_secs as u64, nanos))
            .ok_or_else(|| format!("timestamp out of range: '{}'", s))
    } else {
        // Negative utc_secs with positive fractional nanoseconds moves toward epoch by nanos.
        let abs_secs = utc_secs.unsigned_abs();
        let dur = if nanos == 0 {
            Duration::new(abs_secs, 0)
        } else {
            Duration::new(abs_secs - 1, 1_000_000_000 - nanos)
        };
        UNIX_EPOCH
            .checked_sub(dur)
            .ok_or_else(|| format!("timestamp out of range: '{}'", s))
    }
}

fn split_timezone<'a>(time_and_tz: &'a str, full: &str) -> Result<(&'a str, i64), String> {
    if let Some(time) = time_and_tz
        .strip_suffix('Z')
        .or_else(|| time_and_tz.strip_suffix('z'))
    {
        return Ok((time, 0));
    }

    if let Some(pos) = time_and_tz.rfind(['+', '-']) {
        let time = &time_and_tz[..pos];
        let sign = if time_and_tz.as_bytes()[pos] == b'-' {
            -1i64
        } else {
            1i64
        };
        let tz = &time_and_tz[pos + 1..];
        let (hh_str, mm_str) = tz
            .split_once(':')
            .ok_or_else(|| format!("invalid timezone offset in '{}'", full))?;
        let hh: i64 = parse_fixed_int(Some(hh_str), 2, "timezone hour", full)?;
        let mm: i64 = parse_fixed_int(Some(mm_str), 2, "timezone minute", full)?;
        if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) {
            return Err(format!("timezone offset out of range in '{}'", full));
        }
        return Ok((time, sign * (hh * 3_600 + mm * 60)));
    }

    Err(format!("missing timezone in RFC 3339 timestamp '{}'", full))
}

fn parse_fixed_int<T: std::str::FromStr>(
    part: Option<&str>,
    expected_len: usize,
    label: &str,
    full: &str,
) -> Result<T, String> {
    let p = part.ok_or_else(|| format!("missing {} in '{}'", label, full))?;
    if p.len() != expected_len || !p.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid {} '{}' in '{}'", label, p, full));
    }
    p.parse::<T>()
        .map_err(|_| format!("invalid {} '{}' in '{}'", label, p, full))
}

fn parse_fractional_nanos(frac: &str) -> Result<u32, String> {
    if frac.is_empty() {
        return Ok(0);
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid fractional seconds '{}'", frac));
    }
    let mut nanos: u32 = 0;
    let mut scale: u32 = 100_000_000;
    for b in frac.bytes().take(9) {
        nanos += (b - b'0') as u32 * scale;
        scale /= 10;
    }
    Ok(nanos)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => unreachable!(),
    }
}

/// Howard Hinnant's civil-to-days algorithm: days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}
