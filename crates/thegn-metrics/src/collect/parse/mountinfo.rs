//! Borrowed parser and mount grouping helpers for `/proc/*/mountinfo`.
use std::collections::HashMap;

use super::parse_u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountLine<'a> {
    pub mount_id: u32,
    pub parent_id: u32,
    pub major: u32,
    pub minor: u32,
    pub root: &'a [u8],
    pub mount_point: &'a [u8],
    pub options: &'a [u8],
    pub fstype: &'a [u8],
    pub source: &'a [u8],
    pub super_options: &'a [u8],
}

pub fn parse_line(line: &[u8]) -> Option<MountLine<'_>> {
    let sep = line.windows(3).position(|w| w == b" - ")?;
    let (left, right_with_sep) = line.split_at(sep);
    let right = &right_with_sep[3..];
    let mut left = left.split(|byte| *byte == b' ');
    let mount_id = u32::try_from(parse_u64(left.next()?)?).ok()?;
    let parent_id = u32::try_from(parse_u64(left.next()?)?).ok()?;
    let (major, minor) = super::cgroup::maj_min(left.next()?)?;
    let root = left.next()?;
    let mount_point = left.next()?;
    let options = left.next()?;
    // The kernel writes `fstype SP source SP super_options` with every field
    // mangled, so single spaces are exact separators. `source` is the mount's
    // device name verbatim and may be empty (`mount -t tmpfs "" /mnt`); a
    // whitespace-run split would shift the super options into `source`.
    let mut right = right.trim_ascii_end().splitn(3, |byte| *byte == b' ');
    let fstype = right.next().filter(|value| !value.is_empty())?;
    let source = right.next()?;
    let super_options = right.next().filter(|value| !value.is_empty())?;
    Some(MountLine {
        mount_id,
        parent_id,
        major,
        minor,
        root,
        mount_point,
        options,
        fstype,
        source,
        super_options,
    })
}

pub fn unescape_into(value: &[u8], out: &mut Vec<u8>) {
    out.clear();
    let mut i = 0;
    while i < value.len() {
        if value[i] == b'\\'
            && i + 3 < value.len()
            && let Some(byte) = match &value[i + 1..i + 4] {
                b"040" => Some(b' '),
                b"011" => Some(b'\t'),
                b"012" => Some(b'\n'),
                b"134" => Some(b'\\'),
                _ => None,
            }
        {
            out.push(byte);
            i += 4;
            continue;
        }
        out.push(value[i]);
        i += 1;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountRow {
    pub major_minor: String,
    pub mount: String,
    pub fstype: String,
    pub source: String,
}
fn decode_string(bytes: &[u8]) -> String {
    if !bytes.contains(&b'\\')
        && let Ok(text) = std::str::from_utf8(bytes)
    {
        return text.to_owned();
    }
    let mut out = Vec::with_capacity(bytes.len());
    unescape_into(bytes, &mut out);
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_mountinfo(text: &str) -> Vec<MountRow> {
    text.lines()
        .filter_map(|line| {
            let row = parse_line(line.as_bytes())?;
            let mount = decode_string(row.mount_point);
            let source = decode_string(row.source);
            Some(MountRow {
                major_minor: format!("{}:{}", row.major, row.minor),
                mount,
                fstype: String::from_utf8_lossy(row.fstype).into_owned(),
                source,
            })
        })
        .collect()
}
pub fn hidden(fstype: &str, mount: &str, source: &str) -> bool {
    matches!(
        fstype,
        "rootfs"
            | "sysfs"
            | "proc"
            | "devtmpfs"
            | "cgroup"
            | "cgroup2"
            | "pstore"
            | "squashfs"
            | "rpc_pipefs"
            | "iso9660"
            | "devpts"
            | "hugetlbfs"
            | "mqueue"
            | "tmpfs"
            | "cifs"
            | "nfs"
            | "nfs4"
            | "autofs"
    ) || (mount.starts_with("/sys/")
        || mount == "/sys"
        || mount.starts_with("/proc/")
        || mount == "/proc"
        || ((mount.starts_with("/run/") || mount == "/run") && !mount.starts_with("/run/media")))
        || source.starts_with("sunrpc")
}
pub fn group_mounts(rows: Vec<MountRow>) -> Vec<(Vec<MountRow>, u32)> {
    let mut groups: Vec<Vec<MountRow>> = Vec::new();
    let mut group_index: HashMap<String, usize> = HashMap::new();
    for row in rows
        .into_iter()
        .filter(|r| !hidden(&r.fstype, &r.mount, &r.source))
    {
        let existing = group_index.get(row.major_minor.as_str()).copied();
        if let Some(index) = existing {
            groups[index].push(row);
        } else {
            group_index.insert(row.major_minor.clone(), groups.len());
            groups.push(vec![row]);
        }
    }
    groups
        .into_iter()
        .filter_map(|mut group| {
            group.sort_by_key(|r| r.mount.len());
            let extra_mounts = group.len().saturating_sub(1) as u32;
            (!group.is_empty()).then_some((group, extra_mounts))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{group_mounts, parse_line, parse_mountinfo, unescape_into};
    #[test]
    fn left_fields_preserve_carriage_returns_and_form_feeds() {
        let parsed =
            parse_line(b"1 0 8:1 / /mnt/a\rb rw - ext4 /dev/sda1 rw").unwrap();
        assert_eq!(parsed.mount_point, b"/mnt/a\rb");
        assert_eq!(parsed.options, b"rw");
        let form_feed =
            parse_line(b"2 0 8:1 / /mnt/a\x0cb rw,ro - ext4 /dev/sda1 rw").unwrap();
        assert_eq!(form_feed.mount_point, b"/mnt/a\x0cb");
        assert_eq!(form_feed.options, b"rw,ro");
    }

    #[test]
    fn borrowed_parser_handles_optional_fields_escape_and_bad_prefixes() {
        let line = b"1 0 0:35 /@home /mnt/a\\040b rw - overlay overlay rw";
        let parsed = parse_line(line).unwrap();
        assert_eq!(parsed.mount_id, 1);
        assert_eq!(parsed.fstype, b"overlay");
        let optional =
            parse_line(b"2 1 8:1 / /mnt rw shared:1 master:2 propagate_from:3 - ext4 /dev/sda1 rw")
                .unwrap();
        assert_eq!(optional.mount_point, b"/mnt");
        assert_eq!(optional.super_options, b"rw");
        for end in 0..=line.len() {
            let _parsed = parse_line(&line[..end]);
        }
        assert!(parse_line(b"1 0 8:1 / / rw ext4 /dev/sda1 rw").is_none());
        let empty_source =
            parse_line(b"4 1 0:50 / /mnt/scratch rw - tmpfs  rw,size=1024k\n").unwrap();
        assert_eq!(empty_source.fstype, b"tmpfs");
        assert_eq!(empty_source.source, b"");
        assert_eq!(empty_source.super_options, b"rw,size=1024k");
        assert!(parse_line(b"1 0 8:1 / / rw - ext4 /dev/sda1").is_none());
        let mut output = Vec::new();
        unescape_into(b"a\\040b\\011c\\012d\\134e\\999", &mut output);
        assert_eq!(output, b"a b\tc\nd\\e\\999");
        let rows =
            parse_mountinfo("1 0 0:35 /@home /a rw - btrfs dev rw\n2 0 0:35 / / rw - btrfs dev rw");
        let rows = group_mounts(rows);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, 1);
        assert_eq!(rows[0].0.len(), 2);
        let escaped =
            parse_mountinfo("3 0 8:1 / /mnt/a\\040(deleted) rw - ext4 /dev/disk\\040name rw");
        assert_eq!(escaped[0].mount, "/mnt/a (deleted)");
        assert_eq!(escaped[0].source, "/dev/disk name");
    }
}
