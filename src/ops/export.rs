//! `bp config export`: everything bp knows about this box in one JSON document, for a
//! record of how it is built (keep it in git, diff it after a change), documentation,
//! or rebuilding the same layout later. Reads only; never includes key material.

use clap::Subcommand;
use serde_json::{Value, json};

use super::Ctx;
use crate::model::{Inventory, JSON_VERSION};
use crate::timeutil;

#[derive(Subcommand)]
pub enum ConfigCmd {
    /// Everything about this box as JSON: arrays, volumes, disks, ZFS properties,
    /// snapshots, LUKS keys (paths only), schedules and the config files bp manages
    #[command(after_help = "Examples:
  bp config export                       print it
  bp config export -o /root/box.json     write it to a file
  bp config export | jq '.snapshots | length'")]
    Export {
        /// Write to this file instead of standard output
        #[arg(short, long, value_name = "FILE")]
        output: Option<String>,
        /// Leave out the snapshot list (it can be long)
        #[arg(long)]
        no_snapshots: bool,
    },
    /// Turn an export file into a shell script of bp commands that rebuild the same
    /// storage: one block per array with its volumes, mounts and schedules
    #[command(after_help = "Examples:
  bp config script box.json                 print the script
  bp config script box.json -o rebuild.sh   write it (read it, then sh rebuild.sh)

Nothing runs: read the script, change disks or paths where needed, then run it.
Commands for what this box already has are commented out. Uses only settings from
the file (layouts, properties, sizes, mounts, schedules), never its records
(snapshots, scrub history, disk list, copied files). Not in the script yet: LUKS
(keys), mergerfs + SnapRAID, filesystems on single disks.")]
    Script {
        /// A file written by bp config export
        file: String,
        /// Write the script to this file (made executable) instead of standard output
        #[arg(short, long, value_name = "FILE")]
        output: Option<String>,
    },
}

/// Files bp reads or writes, copied as text. Key files are never included.
const FILES: &[&str] = &[
    "/etc/fstab",
    "/etc/crypttab",
    "/etc/mdadm/mdadm.conf",
    "/etc/mdadm.conf",
    "/etc/snapraid.conf",
    "/usr/local/etc/snapraid.conf",
];

pub fn run(c: &Ctx, cmd: &ConfigCmd, config: &str) -> Result<u8, String> {
    let (output, no_snapshots) = match cmd {
        ConfigCmd::Export {
            output,
            no_snapshots,
        } => (output, no_snapshots),
        ConfigCmd::Script { file, output } => {
            return super::script::run(c, file, output.as_deref(), config);
        }
    };
    let mut inv = crate::detect::inventory(c.host);
    crate::detect::sort_arrays(&mut inv.arrays);
    let doc = export(c, &inv, config, !no_snapshots);
    let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n";
    match output {
        Some(path) => {
            std::fs::write(path, &text).map_err(|e| format!("could not write {path}: {e}"))?;
            eprintln!("wrote {path}");
        }
        None => print!("{text}"),
    }
    Ok(0)
}

pub(crate) fn export(c: &Ctx, inv: &Inventory, config: &str, snapshots: bool) -> Value {
    let mut notes = inv.notes.clone();
    let host = c
        .host
        .read("/proc/sys/kernel/hostname")
        .or_else(|| c.host.read("/etc/hostname"))
        .map(|h| h.trim().to_string());

    let zfs = if c.host.has("zfs") {
        json!({
            "pool_properties": zfs_props(c, &["zpool", "get", "-Hp", "-o", "name,property,value,source", "all"]),
            "dataset_properties": zfs_props(c, &["zfs", "get", "-Hp", "-o", "name,property,value,source", "-s", "local", "all"]),
        })
    } else {
        Value::Null
    };

    let snaps = if snapshots {
        let m = c.machine();
        match super::snapshot::all_snapshots(c, &m, None) {
            Ok(s) => json!(s),
            Err(e) => {
                notes.push(format!("snapshots: {e}"));
                Value::Null
            }
        }
    } else {
        Value::Null
    };

    let keys: Vec<Value> = super::luks::stored_keys(c)
        .into_iter()
        .map(|(name, path, locked)| json!({"name": name, "path": path, "passphrase": locked}))
        .collect();

    let cfg = match c.host.read(config) {
        Some(t) => serde_json::from_str::<Value>(&t).unwrap_or_else(|e| {
            notes.push(format!("{config}: {e}"));
            Value::Null
        }),
        None => Value::Null,
    };

    let mut files = serde_json::Map::new();
    for f in FILES {
        if let Some(t) = c.host.read(f) {
            files.insert(f.to_string(), json!(t));
        }
    }

    // Disks with their stable names first, so the file doesn't change when sdX does.
    json!({
        "version": JSON_VERSION,
        "kind": "blockplane-export",
        "bp_version": env!("BP_VERSION"),
        "host": host,
        "time": timeutil::rfc3339(timeutil::now()),
        "arrays": inv.arrays,
        "standalone_volumes": inv.volumes,
        "disks": inv.disks,
        "zfs": zfs,
        "snapshots": snaps,
        "scrubs": scrubs(c, inv),
        "luks": {"keys": keys},
        "config": cfg,
        "files": files,
        "notes": notes,
    })
}

/// Each scrubbable array's last scrub (ZFS's own record, else what bp recorded).
fn scrubs(c: &Ctx, inv: &Inventory) -> Value {
    let rec = super::scrub::recorded(c.host);
    let rows: Vec<Value> = inv
        .arrays
        .iter()
        .filter(|a| super::scrub::kind(a).is_ok())
        .map(|a| {
            let (t, e) = super::scrub::last_scrub(a, &rec);
            json!({"array": a.name, "last": t.map(timeutil::rfc3339), "errors": e})
        })
        .collect();
    json!(rows)
}

/// `zpool get` / `zfs get` lines, keeping only values set on purpose (source local).
fn zfs_props(c: &Ctx, argv: &[&str]) -> Value {
    let Ok(out) = c.read(argv) else {
        return Value::Null;
    };
    let mut rows = vec![];
    for l in out.lines() {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() < 4 || f[3] != "local" {
            continue;
        }
        rows.push(json!({"name": f[0], "property": f[1], "value": f[2]}));
    }
    json!(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_the_mixed_fixture() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mixed");
        let host = crate::host::FixtureHost::new(&dir);
        let c = Ctx {
            host: &host,
            exec: crate::plan::Exec {
                dry_run: false,
                yes: false,
                json: true,
                no_input: true,
            },
        };
        let inv = crate::detect::inventory(&host);
        let doc = export(&c, &inv, "/etc/blockplane/config.json", true);
        assert_eq!(doc["kind"], "blockplane-export");
        assert_eq!(doc["version"], JSON_VERSION);
        assert!(doc["arrays"].as_array().is_some_and(|a| !a.is_empty()));
        assert!(doc["disks"].as_array().is_some_and(|a| !a.is_empty()));
        // Key material never: only names and paths.
        let text = doc.to_string();
        assert!(!text.contains("BEGIN"), "no key contents");
    }
}
