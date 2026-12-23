//! Text output: sizes, tables and trees.

use crate::model::{Array, Disk, DiskNode, Inventory, Member};

/// 1024-based size: `512B`, `3.6T`, `120G`.
pub fn size(b: u64) -> String {
    const U: [&str; 6] = ["B", "K", "M", "G", "T", "P"];
    let mut v = b as f64;
    let mut i = 0;
    // 1023.7M would print as "1024M": move such values up a unit too.
    while v >= 1023.5 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b}B")
    } else if v < 10.0 {
        format!("{v:.1}{}", U[i])
    } else {
        format!("{v:.0}{}", U[i])
    }
}

fn opt_size(b: Option<u64>) -> String {
    b.map(size).unwrap_or_else(|| "-".into())
}

fn pct(used: Option<u64>, total: Option<u64>) -> Option<String> {
    match (used, total) {
        (Some(u), Some(t)) if t > 0 => Some(format!("{:.0}%", u as f64 * 100.0 / t as f64)),
        _ => None,
    }
}

/// Left-aligned columns separated by two spaces; the last column isn't padded.
pub fn table(rows: &[Vec<String>]) -> String {
    let n = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut w = vec![0; n];
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(visible_len(c));
        }
    }
    let mut out = String::new();
    for r in rows {
        let mut line = String::new();
        for (i, c) in r.iter().enumerate() {
            if i + 1 == r.len() {
                line.push_str(c);
            } else {
                line.push_str(c);
                line.push_str(&" ".repeat(w[i] - visible_len(c) + 2));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Length on screen: characters, not counting color escapes.
fn visible_len(s: &str) -> usize {
    let mut n = 0;
    let mut esc = false;
    for c in s.chars() {
        match (esc, c) {
            (false, '\x1b') => esc = true,
            (true, 'm') => esc = false,
            (true, _) => {}
            (false, _) => n += 1,
        }
    }
    n
}

/// Indent every line of a listing by four spaces (bp's listings are printed this way).
pub fn indent(s: &str) -> String {
    s.lines()
        .map(|l| {
            if l.is_empty() {
                "\n".to_string()
            } else {
                format!("    {l}\n")
            }
        })
        .collect()
}

/// Display options shared by the text views.
#[derive(Clone, Copy)]
pub struct View {
    /// Extra identity columns: WWN, firmware, by-id path.
    pub long: bool,
    /// "Now", for ages like "scrubbed 7d ago" (unix seconds).
    pub now: i64,
}

/// Maker and model as one string: `Samsung SSD 980` or `WDC WD40EFRX-68N32N0`
/// (ATA disks report no useful vendor; their model starts with the maker).
pub fn model(d: &Disk) -> String {
    match (&d.vendor, &d.model) {
        (Some(v), Some(m)) if !m.to_lowercase().starts_with(&v.to_lowercase()) => {
            format!("{v} {m}")
        }
        (_, Some(m)) => m.clone(),
        (Some(v), None) => v.clone(),
        (None, None) => "-".into(),
    }
}

/// The disks (or devices) an array is made of, short: `sdb,sdc,sdd(F)`. Faulty
/// members get (F), spares (S), missing ones show as `-`.
fn member_names(a: &Array) -> String {
    fn walk(n: &DiskNode, out: &mut Vec<String>) {
        match n {
            DiskNode::Group { children, .. } => children.iter().for_each(|c| walk(c, out)),
            DiskNode::Member(m) => {
                let name = m.disk.clone().or(m.device.clone()).unwrap_or_else(|| {
                    if m.state == "missing" {
                        "-".into()
                    } else {
                        m.name.clone()
                    }
                });
                let mark = match m.state.as_str() {
                    "faulty" | "faulted" | "removed" | "unavail" => "(F)",
                    "spare" | "avail" => "(S)",
                    _ => "",
                };
                out.push(format!("{name}{mark}"));
            }
        }
    }
    let mut out = vec![];
    a.disks.iter().for_each(|n| walk(n, &mut out));
    if out.is_empty() {
        "-".into()
    } else {
        out.join(",")
    }
}

fn health_word(a: &Array) -> String {
    match a.health {
        crate::model::Health::Ok => "ok".into(),
        h => h.as_str().to_uppercase(),
    }
}

/// When the array was last checked: `scrub 7d ago`, `sync 1d ago`, `never scrubbed`.
fn last_check(a: &Array, now: i64) -> String {
    use crate::model::Backend;
    if let Some(t) = a.last_sync_time {
        return format!("sync {}", crate::timeutil::ago(now - t));
    }
    match (a.last_scrub_time, a.scrub_errors) {
        (Some(t), Some(e)) if e > 0 => {
            format!("scrub {}, {e} errors", crate::timeutil::ago(now - t))
        }
        (Some(t), _) => format!("scrub {}", crate::timeutil::ago(now - t)),
        (None, _) if a.backends.first() == Some(&Backend::Zfs) => "never scrubbed".into(),
        _ => "-".into(),
    }
}

pub fn ls_table(inv: &Inventory, v: View) -> String {
    let mut out = String::new();
    if inv.arrays.is_empty() {
        out.push_str("no arrays found\n");
    } else {
        let mut rows = vec![
            [
                "NAME", "BACKEND", "LAYOUT", "DISKS", "SIZE", "USED", "USE%", "HEALTH", "MOUNT",
                "CHECKED",
            ]
            .map(String::from)
            .to_vec(),
        ];
        for a in &inv.arrays {
            rows.push(vec![
                a.name.clone(),
                a.backend_label(),
                a.layout.clone(),
                member_names(a),
                opt_size(a.size),
                opt_size(a.used),
                pct(a.used, a.size).unwrap_or_else(|| "-".into()),
                health_word(a),
                a.mountpoint.clone().unwrap_or_else(|| "-".into()),
                last_check(a, v.now),
            ]);
        }
        out.push_str(&table(&rows));
        let problems: Vec<&Array> = inv
            .arrays
            .iter()
            .filter(|a| !a.problems.is_empty())
            .collect();
        if !problems.is_empty() {
            out.push_str("\nproblems:\n");
            for a in problems {
                out.push_str(&format!("  {}: {}\n", a.name, a.problems.join("; ")));
            }
        }
    }
    out.push_str(&others(inv));
    out
}

/// Below the arrays: free disks, and arrays whose disks are here but that aren't
/// active (exported pools, stopped md arrays, old labels).
pub fn others(inv: &Inventory) -> String {
    let mut out = String::new();
    let free: Vec<&Disk> = inv
        .disks
        .iter()
        .filter(|d| d.is_free() && d.used_by.is_empty())
        .collect();
    if !free.is_empty() {
        out.push_str("\nfree disks:\n");
        let rows: Vec<Vec<String>> = free
            .iter()
            .map(|d| {
                vec![
                    format!("  {}", d.name),
                    size(d.size),
                    d.kind.clone(),
                    model(d),
                    d.serial.clone().unwrap_or_else(|| "-".into()),
                ]
            })
            .collect();
        out.push_str(&table(&rows));
    }
    // Group inactive labels by what they belong to: "zfs pool old, not imported: sdg".
    let mut groups: Vec<(String, Vec<String>)> = vec![];
    for d in inv.disks.iter().filter(|d| d.is_free()) {
        for u in d.used_by.iter().filter(|u| u.inactive) {
            match groups.iter_mut().find(|(w, _)| w == &u.what) {
                Some((_, v)) => {
                    if !v.contains(&d.name) {
                        v.push(d.name.clone())
                    }
                }
                None => groups.push((u.what.clone(), vec![d.name.clone()])),
            }
        }
    }
    if !groups.is_empty() {
        out.push_str("\nnot active (bp refuses these disks unless --force):\n");
        for (what, disks) in groups {
            out.push_str(&format!("  {what}: {}\n", disks.join(", ")));
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
pub enum Side {
    Both,
    Disks,
    Volumes,
}

pub fn tree(a: &Array, inv: &Inventory, side: Side, v: View) -> String {
    let mut chain = a
        .backends
        .iter()
        .map(|b| b.as_str().to_string())
        .collect::<Vec<_>>()
        .join(" + ");
    for l in &a.layers {
        chain.push_str(" → ");
        chain.push_str(l);
    }
    let mut out = format!("{}  {chain}  {}  {}\n", a.name, a.layout, health_word(a));
    // Second line: where it is and how full.
    let mut facts = vec![];
    if let Some(d) = &a.device {
        facts.push(format!("/dev/{d}"));
    }
    let lvm = a.backends.first() == Some(&crate::model::Backend::Lvm);
    match &a.mountpoint {
        Some(m) => facts.push(format!("mounted at {m}")),
        None if !lvm => facts.push("not mounted".into()),
        None => {}
    }
    let used = if lvm { "allocated" } else { "used" };
    match (a.size, pct(a.used, a.size)) {
        (Some(s), Some(p)) => {
            facts.push(format!("{} of {} {used} ({p})", opt_size(a.used), size(s)))
        }
        (Some(s), None) => facts.push(size(s)),
        _ => {}
    }
    let checked = last_check(a, v.now);
    if checked != "-" {
        facts.push(checked);
    }
    out.push_str(&format!("   {}\n", facts.join(", ")));
    if let Some(u) = &a.uuid {
        out.push_str(&format!("   uuid {u}\n"));
    }
    for p in &a.problems {
        out.push_str(&format!("   ! {p}\n"));
    }

    let mut rows: Vec<(String, Vec<String>)> = vec![];
    let mut vrows: Vec<(String, Vec<String>)> = vec![];
    let show_disks = side != Side::Volumes;
    let show_vols = side != Side::Disks && !a.volumes.is_empty();
    if show_disks {
        let last = !show_vols;
        rows.push((branch(last, ""), vec!["disks".into()]));
        let pre = if last { "   " } else { "│  " };
        for (i, n) in a.disks.iter().enumerate() {
            disk_rows(n, pre, i + 1 == a.disks.len(), inv, v, &mut rows);
        }
    }
    if show_vols {
        vrows.push((branch(true, ""), vec!["volumes".into()]));
        for (i, v) in a.volumes.iter().enumerate() {
            let mut cols = vec![v.name.clone()];
            let mut note = v.note.clone();
            cols.push(match (&v.mountpoint, v.kind.as_str()) {
                (Some(m), _) if m != &v.name => m.clone(),
                (Some(_), k) => k.to_string(),
                (None, "zvol") => "zvol".into(),
                (None, _) => note.take().unwrap_or_else(|| "(not mounted)".into()),
            });
            cols.push(v.used.or(v.size).map(size).unwrap_or_default());
            if let Some(n) = note {
                cols.push(n);
            }
            vrows.push((branch(i + 1 == a.volumes.len(), "   "), cols));
        }
    }
    // The tree sits under the facts lines, not under the array name.
    for line in aligned(&rows).lines().chain(aligned(&vrows).lines()) {
        out.push_str("   ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn branch(last: bool, pre: &str) -> String {
    format!("{pre}{}", if last { "└─ " } else { "├─ " })
}

fn disk_rows(
    n: &DiskNode,
    pre: &str,
    last: bool,
    inv: &Inventory,
    v: View,
    rows: &mut Vec<(String, Vec<String>)>,
) {
    match n {
        DiskNode::Group {
            name,
            state,
            children,
        } => {
            let mut cols = vec![name.clone()];
            if let Some(s) = state {
                cols.push(s.clone());
            }
            rows.push((branch(last, pre), cols));
            let sub = format!("{pre}{}", if last { "   " } else { "│  " });
            for (i, c) in children.iter().enumerate() {
                disk_rows(c, &sub, i + 1 == children.len(), inv, v, rows);
            }
        }
        DiskNode::Member(m) => rows.push((branch(last, pre), member_cols(m, inv, v))),
    }
}

fn member_cols(m: &Member, inv: &Inventory, v: View) -> Vec<String> {
    let disk: Option<&Disk> = m
        .disk
        .as_ref()
        .and_then(|d| inv.disks.iter().find(|x| &x.name == d));
    let mut cols = vec![];
    if m.name.starts_with("/dev/") {
        cols.push(
            m.disk
                .clone()
                .or(m.device.clone())
                .unwrap_or_else(|| m.name.clone()),
        );
    } else {
        cols.push(m.name.clone());
        cols.push(m.disk.clone().unwrap_or_default());
    }
    cols.push(m.size.map(size).unwrap_or_default());
    cols.push(m.state.clone());
    cols.push(disk.map(model).unwrap_or_default());
    cols.push(disk.and_then(|d| d.serial.clone()).unwrap_or_default());
    if v.long {
        cols.push(disk.and_then(|d| d.wwn.clone()).unwrap_or_default());
        cols.push(
            disk.and_then(|d| d.by_id.as_deref())
                .map(|p| p.trim_start_matches("/dev/disk/by-id/").to_string())
                .unwrap_or_default(),
        );
    }
    cols
}

/// Align the columns of tree rows: the first column absorbs the prefix width.
fn aligned(rows: &[(String, Vec<String>)]) -> String {
    let width = |s: &str| s.chars().count();
    let mut w: Vec<usize> = vec![];
    for (pre, cols) in rows.iter().filter(|(_, c)| c.len() > 2) {
        for (i, c) in cols.iter().enumerate() {
            let cw = if i == 0 {
                width(pre) + width(c)
            } else {
                width(c)
            };
            if w.len() <= i {
                w.push(0);
            }
            w[i] = w[i].max(cw);
        }
    }
    let mut out = String::new();
    for (pre, cols) in rows {
        let mut line = pre.clone();
        for (i, c) in cols.iter().enumerate() {
            line.push_str(c);
            if i + 1 < cols.len() {
                let have = if i == 0 {
                    width(pre) + width(c)
                } else {
                    width(c)
                };
                let want = w.get(i).copied().unwrap_or(0).max(have);
                line.push_str(&" ".repeat(want - have + 2));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Disks in the order `bp disk ls` shows them: one group per array (in `bp ls`
/// order), then free disks, then disks used by something that isn't an array
/// (the OS disk). Each group sorted by name.
pub fn disk_groups<'a>(inv: &Inventory, disks: &[&'a Disk]) -> Vec<Vec<&'a Disk>> {
    let mut left: Vec<&'a Disk> = disks.to_vec();
    let mut groups = vec![];
    for a in &inv.arrays {
        let names: Vec<&str> = leaf_groups(a)
            .into_iter()
            .flat_map(|(_, ms)| ms)
            .filter_map(|m| m.disk.as_deref())
            .collect();
        let (mut g, rest): (Vec<&Disk>, Vec<&Disk>) = left
            .into_iter()
            .partition(|d| names.contains(&d.name.as_str()));
        left = rest;
        if !g.is_empty() {
            g.sort_by(|x, y| natural(&x.name, &y.name));
            groups.push(g);
        }
    }
    let (mut free, mut other): (Vec<&Disk>, Vec<&Disk>) =
        left.into_iter().partition(|d| d.is_free());
    for g in [&mut free, &mut other] {
        if !g.is_empty() {
            g.sort_by(|x, y| natural(&x.name, &y.name));
            groups.push(std::mem::take(g));
        }
    }
    groups
}

/// `sda` < `sdb` < `sdaa`, `nvme0n1` < `nvme1n1`.
fn natural(a: &str, b: &str) -> std::cmp::Ordering {
    (a.len(), a).cmp(&(b.len(), b))
}

/// The disk list. With `lines`, a rule under the header and between groups (for a
/// terminal; scripts get plain rows).
pub fn disk_table(groups: &[Vec<&Disk>], v: View, lines: bool, color: bool) -> String {
    // ARRAY first, as in every listing.
    let mut head = vec!["ARRAY", "NAME", "SIZE", "TYPE", "MODEL", "SERIAL"];
    if v.long {
        head.extend(["WWN", "FIRMWARE", "BY-ID"]);
    }
    head.extend(["STATE", "ROLE", "NOTE"]);
    let mut rows = vec![head.into_iter().map(String::from).collect::<Vec<_>>()];
    // Row index after which a rule goes.
    let mut breaks = vec![0];
    let dash = || "-".to_string();
    for g in groups {
        for d in g {
            let (arrays, roles, note) = disk_arrays(d);
            let mut r = vec![
                arrays,
                d.name.clone(),
                size(d.size),
                d.kind.clone(),
                model(d),
                d.serial.clone().unwrap_or_else(dash),
            ];
            if v.long {
                r.push(d.wwn.clone().unwrap_or_else(dash));
                r.push(d.firmware.clone().unwrap_or_else(dash));
                r.push(
                    d.by_id
                        .as_deref()
                        .map(|p| p.trim_start_matches("/dev/disk/by-id/").to_string())
                        .unwrap_or_else(dash),
                );
            }
            let (word, c) = disk_state(d);
            r.push(match (color, c) {
                (true, Some(c)) => format!("{c}{word}{RESET}"),
                _ => word,
            });
            r.push(roles);
            r.push(note);
            rows.push(r);
        }
        breaks.push(rows.len() - 1);
    }
    breaks.pop();
    ruled(&table(&rows), &breaks, lines)
}

/// A table with a rule after each listed line (0 = under the header), as wide as the
/// table on screen. Only on a terminal (`lines`); plain otherwise, for scripts.
pub fn ruled(text: &str, breaks: &[usize], lines: bool) -> String {
    if !lines {
        return text.to_string();
    }
    let width = text.lines().map(visible_len).max().unwrap_or(0);
    let rule = "-".repeat(width);
    let mut out = String::new();
    for (i, l) in text.lines().enumerate() {
        out.push_str(l);
        out.push('\n');
        if breaks.contains(&i) {
            out.push_str(&rule);
            out.push('\n');
        }
    }
    out
}

/// A disk's state for `bp disk ls`, in `bp map`'s words and colors: from the
/// array it's in, `free`, or `-` when something other than an array uses it.
fn count_disks(nodes: &[crate::model::DiskNode], out: &mut Vec<String>) {
    for n in nodes {
        match n {
            crate::model::DiskNode::Group { children, .. } => count_disks(children, out),
            crate::model::DiskNode::Member(m) => {
                let key = m.disk.clone().unwrap_or_else(|| m.name.clone());
                if !out.contains(&key) {
                    out.push(key);
                }
            }
        }
    }
}

fn free_of(a: &Array) -> Option<u64> {
    a.size.zip(a.used).map(|(s, u)| s.saturating_sub(u))
}

/// `bp array ls --json`: one compact object per array.
pub fn array_json(a: &Array) -> serde_json::Value {
    let mut disks = vec![];
    count_disks(&a.disks, &mut disks);
    serde_json::json!({
        "name": a.name,
        "backends": a.backends,
        "layers": a.layers,
        "layout": a.layout,
        "health": a.health.as_str(),
        "size": a.size,
        "used": a.used,
        "free": free_of(a),
        "disks": disks.len(),
        "mountpoint": a.mountpoint,
    })
}

/// `bp array ls`: one line per array.
pub fn array_table(arrays: &[&Array], color: bool, lines: bool) -> String {
    let mut rows = vec![
        [
            "NAME", "BACKEND", "LAYOUT", "STATE", "SIZE", "USED", "FREE", "USE%", "DISKS",
        ]
        .map(String::from)
        .to_vec(),
    ];
    let opt = |v: Option<u64>| v.map(size).unwrap_or_else(|| "-".into());
    for a in arrays {
        let mut disks = vec![];
        count_disks(&a.disks, &mut disks);
        let mut backend: Vec<&str> = a.backends.iter().map(|b| b.as_str()).collect();
        backend.extend(a.layers.iter().map(String::as_str));
        let word = health_word(a);
        let state = match (color, a.health) {
            (true, crate::model::Health::Ok) => format!("{GREEN}{word}{RESET}"),
            (true, crate::model::Health::Unknown) | (false, _) => word,
            (true, _) => format!("{RED}{word}{RESET}"),
        };
        rows.push(vec![
            a.name.clone(),
            backend.join(" + "),
            a.layout.clone(),
            state,
            opt(a.size),
            opt(a.used),
            opt(free_of(a)),
            match (a.size, a.used) {
                (Some(s), Some(u)) if s > 0 => format!("{}%", u * 100 / s),
                _ => "-".into(),
            },
            disks.len().to_string(),
        ]);
    }
    // A rule under every row, like the groups of `bp volume ls` and `bp disk ls`.
    let breaks: Vec<usize> = (0..rows.len() - 1).collect();
    ruled(&table(&rows), &breaks, lines)
}

/// SIZE and FREE for a volume. One with its own limit (LV, zvol) has its own size,
/// and a mounted LV what is left in it. One without (datasets, subvolumes, mergerfs)
/// has no size of its own: FREE is the array's free space, which every volume on that
/// array uses up.
fn own_limit(a: Option<&Array>, v: &crate::model::Volume) -> (Option<u64>, Option<u64>) {
    match v.kind.as_str() {
        "lv" | "disk" | "partition" => {
            (v.size, v.size.zip(v.used).map(|(s, u)| s.saturating_sub(u)))
        }
        "zvol" => (v.size, None),
        _ => (None, a.and_then(free_of)),
    }
}

/// `bp volume ls --json`. `a` is None for a filesystem on a disk no array uses.
pub fn volume_json(a: Option<&Array>, v: &crate::model::Volume) -> serde_json::Value {
    let (sz, free) = own_limit(a, v);
    serde_json::json!({
        "name": v.name,
        "type": v.kind,
        "array": a.map(|a| &a.name),
        "fs": v.fs,
        "mountpoint": v.mountpoint,
        "used": v.used,
        "size": sz,
        "free": free,
    })
}

/// `bp volume ls`: every volume with its array. SIZE only where the volume has its own
/// limit; FREE is its own where it has one, else its array's free space.
/// `loose` are the filesystems on disks no array uses, listed last with ARRAY `-`.
pub fn volume_table(arrays: &[&Array], loose: &[crate::model::Volume], lines: bool) -> String {
    let mut rows = vec![
        [
            "ARRAY", "NAME", "TYPE", "FS", "MOUNT", "USED", "SIZE", "FREE",
        ]
        .map(String::from)
        .to_vec(),
    ];
    let opt = |v: Option<u64>| v.map(size).unwrap_or_else(|| "-".into());
    // A rule under the header and between arrays, as in `bp disk ls`.
    let mut breaks = vec![0];
    let groups = arrays
        .iter()
        .filter(|a| !a.volumes.is_empty())
        .map(|a| (Some(*a), a.volumes.as_slice()))
        .chain((!loose.is_empty()).then_some((None, loose)));
    for (a, vols) in groups {
        if rows.len() > 1 {
            breaks.push(rows.len() - 1);
        }
        for v in vols {
            let (sz, free) = own_limit(a, v);
            let name = if v.kind == "subvolume" && v.name.trim_matches('/').is_empty() {
                "(top level)".to_string()
            } else {
                v.name.clone()
            };
            rows.push(vec![
                a.map(|a| a.name.clone()).unwrap_or_else(|| "-".into()),
                name,
                v.kind.clone(),
                v.fs.clone().unwrap_or_else(|| "-".into()),
                v.mountpoint.clone().unwrap_or_else(|| "-".into()),
                opt(v.used),
                opt(sz),
                opt(free),
            ]);
        }
    }
    if rows.len() == 1 {
        return "no volumes\n".into();
    }
    ruled(&table(&rows), &breaks, lines)
}

/// For `bp disk ls`: the arrays a disk is in (comma-joined when its partitions are in
/// several), their roles, and a note for any other use or stale label.
pub fn disk_arrays(d: &Disk) -> (String, String, String) {
    let mut arrays: Vec<&str> = vec![];
    let mut roles: Vec<&str> = vec![];
    let mut other: Vec<String> = vec![];
    for u in &d.used_by {
        match (&u.array, u.inactive) {
            (Some(a), false) => {
                if !arrays.contains(&a.as_str()) {
                    arrays.push(a);
                }
                if let Some(r) = u.role.as_deref() {
                    if !roles.contains(&r) {
                        roles.push(r);
                    }
                }
            }
            (_, true) => other.push(format!("[{}]", u.what)),
            // Filesystems and LUKS volumes are listed under VOLUMES instead.
            (None, false) if matches!(u.kind.as_str(), "filesystem" | "luks") => {}
            (None, false) => other.push(u.what.clone()),
        }
    }
    let join = |v: &[&str]| {
        if v.is_empty() {
            "-".to_string()
        } else {
            v.join(",")
        }
    };
    (join(&arrays), join(&roles), other.join("; "))
}

pub fn disk_state(d: &Disk) -> (String, Option<&'static str>) {
    if d.is_free() {
        return ("free".into(), None);
    }
    if !d.used_by.iter().any(|u| !u.inactive && u.array.is_some()) {
        return ("used".into(), None);
    }
    match d
        .used_by
        .iter()
        .filter(|u| !u.inactive)
        .find_map(|u| u.state.as_deref())
    {
        // A role, not a state: the array reports no problem with it.
        Some("data" | "parity" | "log" | "cache") => ("ok".into(), Some(GREEN)),
        Some(st) => {
            let (w, c) = box_state(st);
            (w, Some(c))
        }
        None => ("-".into(), None),
    }
}

/// What uses a disk. With `parts`, each use names its partition (`sda1: ...`).
pub fn used_by(d: &Disk, parts: bool) -> String {
    let label = |u: &crate::model::Usage| {
        if !parts || u.device == d.name {
            u.what.clone()
        } else {
            format!("{}: {}", u.device, u.what)
        }
    };
    let active: Vec<String> = d
        .used_by
        .iter()
        .filter(|u| !u.inactive)
        .map(label)
        .collect();
    let stale: Vec<String> = d.used_by.iter().filter(|u| u.inactive).map(label).collect();
    let mut s = if active.is_empty() {
        "free".to_string()
    } else {
        active.join("; ")
    };
    if !stale.is_empty() {
        s.push_str(&format!(" [{}]", stale.join("; ")));
    }
    s
}

/// A disk's state word and its color.
fn box_state(state: &str) -> (String, &'static str) {
    match state {
        "online" | "active" | "in_sync" | "device" | "pv" | "ok" => ("ok".into(), GREEN),
        "spare" | "avail" => ("spare".into(), YELLOW),
        "faulty" | "faulted" | "unavail" | "removed" | "missing" | "offline" => {
            (state.to_uppercase(), RED)
        }
        s if s.starts_with("pv") => ("ok".into(), GREEN),
        s => (s.into(), YELLOW),
    }
}

const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";

/// The leaf groups of an array's disks: (label, members). Plain arrays have one
/// unlabeled group.
fn leaf_groups(a: &Array) -> Vec<(Option<String>, Vec<&Member>)> {
    fn walk<'a>(
        n: &'a DiskNode,
        label: Option<String>,
        out: &mut Vec<(Option<String>, Vec<&'a Member>)>,
    ) {
        match n {
            DiskNode::Member(m) => match out.last_mut() {
                Some((l, v)) if *l == label => v.push(m),
                _ => out.push((label, vec![m])),
            },
            DiskNode::Group { name, children, .. } => {
                let l = match &label {
                    Some(p) => format!("{p} / {name}"),
                    None => name.clone(),
                };
                for c in children {
                    walk(c, Some(l.clone()), out);
                }
            }
        }
    }
    let mut out = vec![];
    for n in &a.disks {
        walk(n, None, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size(512), "512B");
        assert_eq!(size(4_000_787_030_016), "3.6T");
        assert_eq!(size(120 * 1024 * 1024 * 1024), "120G");
        assert_eq!(size(1024 * 1024 * 1024 - 280 * 1024), "1.0G", "not 1024M");
    }

    #[test]
    fn tables() {
        let t = table(&[
            vec!["A".into(), "BB".into()],
            vec!["CCC".into(), "D".into()],
        ]);
        assert_eq!(t, "A    BB\nCCC  D\n");
    }
}
