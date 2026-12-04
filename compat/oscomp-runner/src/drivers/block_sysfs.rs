//! Read-only sysfs attributes of registered whole disks and their partitions.
use super::blockdev::{BlockNode, nodes};
use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};

const ATTRIBUTES: &[&str] = &["dev", "size", "ro", "stat", "uevent"];

enum Entry<'a> {
    Sys,
    Block,
    Dev,
    ByNumber,
    Node(&'static BlockNode),
    Attribute(&'static BlockNode, &'a str),
}

fn entry(path: &str) -> Option<Entry<'_>> {
    match path {
        "/sys" => return Some(Entry::Sys),
        "/sys/dev" => return Some(Entry::Dev),
        "/sys/dev/block" => return Some(Entry::ByNumber),
        "/sys/block" => return Some(Entry::Block),
        _ => {}
    }
    let (node, suffix) = if let Some(path) = path.strip_prefix("/sys/block/") {
        let (name, rest) = path.split_once('/').unwrap_or((path, ""));
        let mut node = nodes().find(|n| n.parent().is_none() && n.name == name)?;
        let (first, tail) = rest.split_once('/').unwrap_or((rest, ""));
        if let Some(child) =
            nodes().find(|n| n.parent().is_some_and(|p| p.name == name) && n.name == first)
        {
            node = child;
            (node, tail)
        } else {
            (node, rest)
        }
    } else if let Some(path) = path.strip_prefix("/sys/dev/block/") {
        let (number, rest) = path.split_once('/').unwrap_or((path, ""));
        let (major, minor) = number.split_once(':')?;
        let (major, minor) = (major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?);
        (
            nodes().find(|n| n.major == major && n.minor == minor)?,
            rest,
        )
    } else {
        return None;
    };
    if suffix.is_empty() {
        return Some(Entry::Node(node));
    }
    (ATTRIBUTES.contains(&suffix) || (suffix == "partition" && node.parent().is_some()))
        .then_some(Entry::Attribute(node, suffix))
}

pub fn is_dir(path: &str) -> Option<bool> {
    entry(path).map(|e| !matches!(e, Entry::Attribute(..)))
}

pub fn entries(path: &str) -> Option<Vec<(String, bool)>> {
    let dirs = |items: &[&str]| items.iter().map(|n| (n.to_string(), true)).collect();
    Some(match entry(path)? {
        Entry::Sys => dirs(&["block", "dev"]),
        Entry::Dev => dirs(&["block"]),
        Entry::Block => nodes()
            .filter(|n| n.parent().is_none())
            .map(|n| (n.name.to_string(), true))
            .collect(),
        Entry::ByNumber => nodes()
            .map(|n| (format!("{}:{}", n.major, n.minor), true))
            .collect(),
        Entry::Node(node) => {
            let mut entries: Vec<_> = ATTRIBUTES.iter().map(|n| (n.to_string(), false)).collect();
            if node.parent().is_some() {
                entries.push(("partition".to_string(), false));
            }
            entries.extend(
                nodes()
                    .filter(|n| n.parent().is_some_and(|p| p.name == node.name))
                    .map(|n| (n.name.to_string(), true)),
            );
            entries
        }
        Entry::Attribute(..) => return None,
    })
}

pub fn content(path: &str) -> Option<Vec<u8>> {
    let Entry::Attribute(node, attr) = entry(path)? else {
        return None;
    };
    let text = match attr {
        "dev" => format!("{}:{}\n", node.major, node.minor),
        "size" => format!("{}\n", node.size_bytes() / 512),
        "ro" => format!("{}\n", u8::from(node.read_only())),
        "partition" => format!("{}\n", node.minor),
        "stat" => node.stats_line(),
        "uevent" => {
            let ty = if node.parent().is_some() {
                "partition"
            } else {
                "disk"
            };
            let mut text = format!(
                "MAJOR={}\nMINOR={}\nDEVNAME={}\nDEVTYPE={}\n",
                node.major, node.minor, node.name, ty
            );
            if node.parent().is_some() {
                text.push_str(&format!("PARTN={}\n", node.minor));
            }
            text
        }
        _ => return None,
    };
    Some(text.into_bytes())
}
