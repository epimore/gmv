use std::{
    fs, io,
    ops::RangeInclusive,
    path::{Path, PathBuf},
};

pub(super) fn millicores() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let membership = fs::read_to_string("/proc/self/cgroup").ok()?;
    let mounts = fs::read_to_string("/proc/self/mountinfo").ok()?;
    capacity(
        &status,
        &membership,
        &mounts,
        |path| match fs::read_to_string(path) {
            Ok(contents) => Ok(Some(contents)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        },
    )
}

fn capacity(
    status: &str,
    membership: &str,
    mounts: &str,
    read: impl Fn(&Path) -> io::Result<Option<String>>,
) -> Option<u32> {
    let mut cpus = cpu_list(
        status
            .lines()
            .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))?,
    )?;
    let unified = membership.lines().find_map(|line| line.strip_prefix("0::"));
    let controller_group = |controller| {
        membership.lines().find_map(|line| {
            let (_, rest) = line.split_once(':')?;
            let (controllers, group) = rest.split_once(':')?;
            controllers
                .split(',')
                .any(|value| value == controller)
                .then_some(group)
        })
    };
    let mut quota_millicores = u128::MAX;
    for controller in ["cpu", "cpuset"] {
        let (group, v2) = match (controller_group(controller), unified) {
            (Some(group), _) => (group, false),
            (None, Some(group)) => (group, true),
            (None, None) => continue,
        };
        let (mount, mut path) = cgroup_path(mounts, group, v2, controller)?;
        loop {
            if controller == "cpu" {
                if v2 {
                    if let Some(value) = read(&path.join("cpu.max")).ok()? {
                        let mut parts = value.split_whitespace();
                        let quota = parts.next()?;
                        let period = parts.next()?.parse().ok()?;
                        if quota != "max" {
                            quota_millicores =
                                quota_millicores.min(quota_fraction(quota.parse().ok()?, period)?);
                        }
                    }
                } else {
                    let quota: i64 = read(&path.join("cpu.cfs_quota_us"))
                        .ok()??
                        .trim()
                        .parse()
                        .ok()?;
                    if quota != -1 {
                        let period = read(&path.join("cpu.cfs_period_us"))
                            .ok()??
                            .trim()
                            .parse()
                            .ok()?;
                        quota_millicores = quota_millicores
                            .min(quota_fraction(u64::try_from(quota).ok()?, period)?);
                    }
                }
            } else {
                let effective_name = if v2 {
                    "cpuset.cpus.effective"
                } else {
                    "cpuset.effective_cpus"
                };
                let value = match read(&path.join(effective_name)).ok()? {
                    Some(value) => Some(value),
                    None => read(&path.join("cpuset.cpus")).ok()?,
                };
                if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
                    let available = cpu_list(&value)?;
                    cpus = cpus
                        .iter()
                        .flat_map(|left| {
                            available.iter().filter_map(move |right| {
                                let start = (*left.start()).max(*right.start());
                                let end = (*left.end()).min(*right.end());
                                (start <= end).then_some(start..=end)
                            })
                        })
                        .collect();
                }
            }
            if path == mount || !path.pop() {
                break;
            }
        }
    }
    let affine_millicores = cpus
        .iter()
        .map(|range| u128::from(*range.end()) - u128::from(*range.start()) + 1)
        .sum::<u128>()
        * 1000;
    Some(
        affine_millicores
            .min(quota_millicores)
            .min(u128::from(u32::MAX)) as u32,
    )
}

fn quota_fraction(quota: u64, period: u64) -> Option<u128> {
    (u128::from(quota) * 1000).checked_div(u128::from(period))
}

fn cgroup_path(
    mounts: &str,
    group: &str,
    v2: bool,
    controller: &str,
) -> Option<(PathBuf, PathBuf)> {
    mounts
        .lines()
        .filter_map(|line| {
            let (fields, fs) = line.split_once(" - ")?;
            let mut fs = fs.split_whitespace();
            let kind = fs.next()?;
            fs.next()?;
            let options = fs.next()?;
            if (v2 && kind != "cgroup2")
                || (!v2
                    && (kind != "cgroup" || !options.split(',').any(|value| value == controller)))
            {
                return None;
            }
            let mut fields = fields.split_whitespace().skip(3);
            let root = mountinfo_path(fields.next()?);
            let mount = mountinfo_path(fields.next()?);
            let relative = Path::new(group).strip_prefix(&root).ok()?;
            if relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                return None;
            }
            let path = mount.join(relative);
            Some((root.components().count(), mount, path))
        })
        .min_by_key(|(depth, _, _)| *depth)
        .map(|(_, mount, path)| (mount, path))
}

fn mountinfo_path(field: &str) -> PathBuf {
    PathBuf::from(
        field
            .replace(r"\040", " ")
            .replace(r"\011", "\t")
            .replace(r"\012", "\n")
            .replace(r"\134", "\\"),
    )
}

fn cpu_list(value: &str) -> Option<Vec<RangeInclusive<u32>>> {
    let mut ranges = Vec::new();
    for item in value.trim().split(',') {
        let (start, end) = item.split_once('-').unwrap_or((item, item));
        let range = start.parse::<u32>().ok()?..=end.parse::<u32>().ok()?;
        if range.is_empty()
            || ranges
                .last()
                .is_some_and(|previous: &RangeInclusive<u32>| previous.end() >= range.start())
        {
            return None;
        }
        ranges.push(range);
    }
    Some(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_quota_and_ancestor_limits_are_preserved() {
        let mounts = "10 9 0:10 / /cg rw - cgroup2 cgroup rw";
        for (quota, expected) in [
            (50_000, 500),
            (100_000, 1000),
            (150_000, 1500),
            (200_000, 2000),
            (300_000, 2000),
        ] {
            let detected = capacity(
                "Cpus_allowed_list: 1-3,5",
                "0::/parent/child",
                mounts,
                |path| {
                    Ok(match path.to_str().unwrap() {
                        "/cg/parent/child/cpu.max" => Some(format!("{quota} 100000")),
                        "/cg/parent/cpu.max" => Some("200000 100000".into()),
                        "/cg/parent/cpuset.cpus.effective" => Some("0-2,4".into()),
                        "/cg/cpu.max" => Some("max 100000".into()),
                        _ => None,
                    })
                },
            );
            assert_eq!(detected, Some(expected));
        }
    }

    #[test]
    fn legacy_controller_mount_roots_are_resolved_independently() {
        let mounts = r"10 9 0:10 /my\040svc /cg\040cpu rw - cgroup cgroup rw,cpu,cpuacct
11 9 0:11 /my\040svc /sets rw - cgroup cgroup rw,cpuset";
        let detected = capacity(
            "Cpus_allowed_list: 1,3",
            "2:cpu,cpuacct:/my svc/app
3:cpuset:/my svc/app",
            mounts,
            |path| {
                Ok(match path.to_str().unwrap() {
                    "/cg cpu/app/cpu.cfs_quota_us" => Some("-1".into()),
                    "/cg cpu/cpu.cfs_quota_us" => Some("150000".into()),
                    "/cg cpu/cpu.cfs_period_us" => Some("100000".into()),
                    "/sets/app/cpuset.cpus" => Some("1,3".into()),
                    _ => None,
                })
            },
        );
        assert_eq!(detected, Some(1500));
    }
}
