//! Pure parsing for the host's cgroup and CPU placement diagnostics.

/// Host family used when interpreting cgroup and scheduling facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementHost {
    Linux,
    MacOs,
    Other,
}

/// One cgroup directory's CPU controller values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupFiles<'a> {
    pub path: &'a str,
    pub controllers: Option<&'a str>,
    pub cpu_max: Option<&'a str>,
    pub cpu_weight: Option<&'a str>,
    pub cpu_stat: Option<&'a str>,
}

/// Parsed CPU placement for the current process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupPlacement {
    pub host: PlacementHost,
    pub path: Option<String>,
    pub delegated_v2: bool,
    pub cpu_max: Option<String>,
    pub cpu_weight: Option<String>,
    pub nr_throttled: Option<u64>,
    pub throttled_usec: Option<u64>,
    pub nice_level: Option<i32>,
}

/// Parse `/proc/self/cgroup` and the already-read controller files for one path.
///
/// File access is deliberately outside this function so fixtures can exercise
/// delegated v2, v1-only and macOS reports without depending on the host.
pub fn parse_placement(
    host: PlacementHost,
    self_cgroup: Option<&str>,
    files: &[CgroupFiles<'_>],
    nice_level: Option<i32>,
) -> CgroupPlacement {
    let path = (host == PlacementHost::Linux)
        .then(|| self_cgroup.and_then(unified_path))
        .flatten();
    let level = path
        .as_deref()
        .and_then(|path| files.iter().find(|files| files.path == path));
    let delegated_v2 = level
        .and_then(|files| files.controllers)
        .is_some_and(|controllers| controllers.split_whitespace().any(|name| name == "cpu"));
    let (nr_throttled, throttled_usec) = level
        .and_then(|files| files.cpu_stat)
        .map(parse_cpu_stat)
        .unwrap_or((None, None));
    CgroupPlacement {
        host,
        path,
        delegated_v2,
        cpu_max: level.and_then(|files| files.cpu_max).map(str::to_owned),
        cpu_weight: level.and_then(|files| files.cpu_weight).map(str::to_owned),
        nr_throttled,
        throttled_usec,
        nice_level: (host == PlacementHost::MacOs)
            .then_some(nice_level)
            .flatten(),
    }
}

fn unified_path(line: &str) -> Option<String> {
    line.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(|path| {
            let path = path.trim();
            if path.is_empty() {
                "/".to_string()
            } else if path.starts_with('/') {
                path.to_string()
            } else {
                format!("/{path}")
            }
        })
}

fn parse_cpu_stat(stat: &str) -> (Option<u64>, Option<u64>) {
    let mut nr_throttled = None;
    let mut throttled_usec = None;
    for line in stat.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        match name {
            "nr_throttled" => nr_throttled = value.parse().ok(),
            "throttled_usec" => throttled_usec = value.parse().ok(),
            _ => {}
        }
    }
    (nr_throttled, throttled_usec)
}

#[cfg(test)]
mod tests {
    use super::{CgroupFiles, CgroupPlacement, PlacementHost, parse_placement};

    #[test]
    fn parses_delegated_v2_cpu_placement_and_throttling() {
        let files = [CgroupFiles {
            path: "/user.slice/user-1000.slice/thegn.slice",
            controllers: Some("cpu memory pids"),
            cpu_max: Some("250000 100000"),
            cpu_weight: Some("75"),
            cpu_stat: Some("usage_usec 99\nnr_throttled 4\nthrottled_usec 800"),
        }];
        assert_eq!(
            parse_placement(
                PlacementHost::Linux,
                Some("0::/user.slice/user-1000.slice/thegn.slice\n"),
                &files,
                None,
            ),
            CgroupPlacement {
                host: PlacementHost::Linux,
                path: Some("/user.slice/user-1000.slice/thegn.slice".into()),
                delegated_v2: true,
                cpu_max: Some("250000 100000".into()),
                cpu_weight: Some("75".into()),
                nr_throttled: Some(4),
                throttled_usec: Some(800),
                nice_level: None,
            }
        );
    }

    #[test]
    fn reports_v1_only_host_without_unified_cpu_controller() {
        let placement = parse_placement(
            PlacementHost::Linux,
            Some("2:cpu,cpuacct:/user.slice\n"),
            &[],
            None,
        );
        assert_eq!(placement.path, None);
        assert!(!placement.delegated_v2);
    }

    #[test]
    fn reports_macos_nice_level_without_cgroup_values() {
        let placement = parse_placement(PlacementHost::MacOs, None, &[], Some(10));
        assert_eq!(placement.nice_level, Some(10));
        assert_eq!(placement.path, None);
        assert!(!placement.delegated_v2);
    }
}
