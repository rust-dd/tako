//! How much memory the process may use, and the size [`MEMORY_BUDGET_ENV`] asks for.

use std::sync::LazyLock;

use super::MEMORY_BUDGET_ENV;

/// Assumed where the system does not tell.
const UNKNOWN: u64 = 4 << 30;

/// `percent` of the memory the process may use.
pub(super) fn percent(percent: u8) -> usize {
  static TOTAL: LazyLock<u64> = LazyLock::new(|| system::limit().unwrap_or(UNKNOWN));
  let share = *TOTAL / 100 * u64::from(percent.min(100));
  usize::try_from(share).unwrap_or(usize::MAX)
}

/// The size in [`MEMORY_BUDGET_ENV`], `None` when it is unset or empty.
pub(super) fn from_env() -> Result<Option<usize>, &'static str> {
  let Some(value) = std::env::var_os(MEMORY_BUDGET_ENV) else {
    return Ok(None);
  };
  match value.to_str().map(str::trim) {
    Some("") => Ok(None),
    Some(value) => parse(value).map(Some),
    None => Err(MALFORMED),
  }
}

const MALFORMED: &str = "must be `off`, a percentage like `25%`, or a size like `512MiB`";

fn parse(value: &str) -> Result<usize, &'static str> {
  if value.eq_ignore_ascii_case("off") {
    return Ok(usize::MAX);
  }
  let digits = value.bytes().take_while(u8::is_ascii_digit).count();
  let (number, unit) = value.split_at(digits);
  let number = number.parse::<usize>().map_err(|_| MALFORMED)?;
  let unit = unit.trim_start();
  let bytes = if unit == "%" {
    u8::try_from(number)
      .ok()
      .filter(|number| *number <= 100)
      .map(percent)
  } else {
    scale(unit).and_then(|scale| number.checked_mul(scale))
  };
  match bytes {
    Some(0) => Err("must be more than zero"),
    Some(bytes) => Ok(bytes),
    None => Err(MALFORMED),
  }
}

/// `Mi` and `MiB` count in 1024s, `M` and `MB` in 1000s, as in Kubernetes quantities.
fn scale(unit: &str) -> Option<usize> {
  let unit = unit.to_ascii_lowercase();
  let unit = unit.strip_suffix('b').unwrap_or(&unit);
  let (prefix, base) = match unit.strip_suffix('i') {
    Some(prefix) => (prefix, 1024usize),
    None => (unit, 1000),
  };
  match prefix {
    "" if base == 1000 => Some(1),
    "k" => Some(base),
    "m" => base.checked_pow(2),
    "g" => base.checked_pow(3),
    "t" => base.checked_pow(4),
    _ => None,
  }
}

#[cfg(target_os = "linux")]
mod system {
  use std::fs::read_to_string;
  use std::path::Path;

  /// The lowest of the machine's memory and the limits of the process's control groups.
  pub(super) fn limit() -> Option<u64> {
    machine().into_iter().chain(groups()).min()
  }

  fn machine() -> Option<u64> {
    let info = read_to_string("/proc/meminfo").ok()?;
    let line = info
      .lines()
      .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib = line.trim().strip_suffix("kB")?.trim_end();
    kib.parse::<u64>().ok()?.checked_mul(1024)
  }

  fn groups() -> Option<u64> {
    let groups = read_to_string("/proc/self/cgroup").ok()?;
    groups.lines().filter_map(group).min()
  }

  /// The limit behind one `hierarchy:controllers:path` line; version 2 names no controllers.
  fn group(line: &str) -> Option<u64> {
    let mut parts = line.splitn(3, ':').skip(1);
    let (controllers, path) = (parts.next()?, parts.next()?);
    let (root, file) = if controllers.is_empty() {
      ("/sys/fs/cgroup", "memory.max")
    } else if controllers.split(',').any(|name| name == "memory") {
      ("/sys/fs/cgroup/memory", "memory.limit_in_bytes")
    } else {
      return None;
    };
    // A parent's limit binds too, and a container may see only the root of its own group.
    Path::new(path.trim_start_matches('/'))
      .ancestors()
      .filter_map(|group| {
        let limit = read_to_string(Path::new(root).join(group).join(file)).ok()?;
        limit.trim().parse::<u64>().ok()
      })
      .min()
  }
}

#[cfg(not(target_os = "linux"))]
mod system {
  pub(super) fn limit() -> Option<u64> {
    None
  }
}
