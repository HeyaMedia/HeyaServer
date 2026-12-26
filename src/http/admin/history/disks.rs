//! What the devices below the mounted volumes read and wrote.
#[cfg(target_os = "linux")]
pub(super) use linux::Counters;
#[cfg(not(target_os = "linux"))]
pub(super) use other::Counters;

#[cfg(not(target_os = "linux"))]
mod other {
    use std::collections::HashSet;
    use sysinfo::Disks;

    pub(in super::super) struct Counters(Disks);

    impl Counters {
        pub(in super::super) fn new() -> Option<Self> {
            Disks::new_with_refreshed_list().ok().map(Self)
        }

        /// Bytes read and written since the last call.
        pub(in super::super) fn moved(&mut self) -> (u64, u64) {
            self.0.refresh(true);
            // Volumes of one device report the same counters.
            let mut devices = HashSet::new();
            let (mut read, mut written) = (0, 0);
            for usage in self.0.iter().map(|disk| disk.usage()) {
                if devices.insert((usage.total_read_bytes, usage.total_written_bytes)) {
                    read += usage.read_bytes;
                    written += usage.written_bytes;
                }
            }
            (read, written)
        }
    }
}

/// A container has no file in `/dev` for the device of a mounted volume, so
/// its name leads nowhere there. The numbers of the device do.
#[cfg(any(target_os = "linux", test))]
mod linux {
    use std::collections::HashMap;

    /// The kernel counts in these, whatever the device uses.
    const SECTOR: u64 = 512;

    #[cfg(target_os = "linux")]
    pub(in super::super) struct Counters(HashMap<String, (u64, u64)>);

    #[cfg(target_os = "linux")]
    impl Counters {
        pub(in super::super) fn new() -> Option<Self> {
            read().map(Self)
        }

        /// Bytes read and written since the last call. A device that was not
        /// there then starts to count now.
        pub(in super::super) fn moved(&mut self) -> (u64, u64) {
            let Some(now) = read() else {
                return (0, 0);
            };
            let sums = moved(&self.0, &now);
            self.0 = now;
            sums
        }
    }

    #[cfg(target_os = "linux")]
    fn read() -> Option<HashMap<String, (u64, u64)>> {
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        let stats = std::fs::read_to_string("/proc/diskstats").ok()?;
        Some(mounted(&mounts, &stats))
    }

    fn moved(
        before: &HashMap<String, (u64, u64)>,
        now: &HashMap<String, (u64, u64)>,
    ) -> (u64, u64) {
        now.iter()
            .filter_map(|(device, now)| Some((before.get(device)?, now)))
            .fold((0, 0), |sum, (before, now)| {
                (
                    sum.0 + now.0.saturating_sub(before.0),
                    sum.1 + now.1.saturating_sub(before.1),
                )
            })
    }

    /// The counters of each device that holds a mounted volume, by name. Btrfs
    /// gives its volumes numbers of their own, so there the name has to do. ZFS
    /// names no device and is not counted.
    fn mounted(mounts: &str, stats: &str) -> HashMap<String, (u64, u64)> {
        let mut numbers = HashMap::new();
        let mut devices = HashMap::new();
        for line in stats.lines() {
            let fields: Vec<&str> = line.split_ascii_whitespace().collect();
            let [major, minor, name, _, _, read, _, _, _, written, ..] = fields[..] else {
                continue;
            };
            let (Ok(read), Ok(written)) = (read.parse::<u64>(), written.parse::<u64>()) else {
                continue;
            };
            numbers.insert(format!("{major}:{minor}"), name);
            devices.insert(
                name,
                (read.saturating_mul(SECTOR), written.saturating_mul(SECTOR)),
            );
        }
        mounts
            .lines()
            .filter_map(|line| {
                let number = line.split_ascii_whitespace().nth(2)?;
                let source = line
                    .split_once(" - ")
                    .and_then(|(_, volume)| volume.split_ascii_whitespace().nth(1))
                    .and_then(|source| source.strip_prefix("/dev/"));
                let name = numbers.get(number).copied().or(source)?;
                Some((name.to_owned(), *devices.get(name)?))
            })
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const STATS: &str = " 259 0 nvme0n1 10 0 999 0 10 0 999 0 0 0 0
   9 127 md127 5 0 100 0 7 0 200 0 0 0 0
   8 1 sda1 5 0 30 0 7 0 40 0 0 0 0
   8 17 sdb1 5 0 1 0 7 0 1 0 0 0 0
";
        const MOUNTS: &str = "\
1 0 0:49 / /storage ro,noatime - zfs storage ro
2 0 9:127 /data /var/lib/heya rw,noatime shared:5 - xfs /dev/md127 rw
3 0 9:127 /hosts /etc/hosts rw - xfs /dev/md127 rw
4 0 0:31 / /pool rw - btrfs /dev/sda1 rw
5 0 0:5 / /proc rw - proc proc rw
";

        #[test]
        fn a_volume_is_counted_once_and_by_its_numbers() {
            let found = mounted(MOUNTS, STATS);
            assert_eq!(found.len(), 2, "{found:?}");
            assert_eq!(found["md127"], (100 * 512, 200 * 512));
            assert_eq!(found["sda1"], (30 * 512, 40 * 512));
        }

        #[test]
        fn only_what_moved_since_the_last_look_counts() {
            let counters = |rows: &[(&str, u64, u64)]| {
                rows.iter()
                    .map(|(name, read, written)| (name.to_string(), (*read, *written)))
                    .collect::<HashMap<_, _>>()
            };
            // One device is new, and one was replaced and counts from zero.
            let before = counters(&[("a", 10, 20), ("gone", 5, 5), ("again", 900, 900)]);
            let now = counters(&[("a", 15, 27), ("new", 1_000, 1_000), ("again", 1, 1)]);
            assert_eq!(moved(&before, &now), (5, 7));
        }
    }
}
