//! Walking the user through missing arguments (keyboard only).
//!
//! Every command that needs a name, a disk or a value asks for it when it was left
//! out: a numbered list to pick from, or a line to type. Afterwards bp prints the
//! full command, so the next time it can be typed or scripted. Without a terminal
//! (`--no-input`, `--json`, piped, cron) it never waits: it prints the list and
//! fails with exit 1.

use std::io::IsTerminal;

use crate::model::Backend;
use crate::ops::Ctx;
use crate::safety::{self, Machine};

/// Whether bp may ask: a terminal, no --no-input, no --json.
pub fn can_ask(c: &Ctx) -> bool {
    !c.json() && !c.exec.no_input && std::io::stdin().is_terminal()
}

fn read_line() -> Result<String, String> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    Ok(line.trim().to_string())
}

thread_local! {
    /// Lines shown under the next list: things that look usable but aren't, and why
    /// (a disk with partitions, say). Set by the item builders, cleared when shown.
    static NOT_SELECTABLE: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(vec![]) };
}

/// Add lines to show under the next list (things that look usable but aren't yet).
pub fn not_selectable(lines: Vec<String>) {
    NOT_SELECTABLE.with(|n| {
        let mut n = n.borrow_mut();
        for l in lines {
            if !n.contains(&l) {
                n.push(l);
            }
        }
    });
}

fn show_not_selectable(tty: bool) {
    let lines = NOT_SELECTABLE.with(|n| std::mem::take(&mut *n.borrow_mut()));
    if lines.is_empty() {
        return;
    }
    let out: Vec<String> = std::iter::once("  not selectable:".to_string())
        .chain(lines.iter().map(|l| format!("    -  {l}")))
        .collect();
    for l in out {
        if tty {
            eprintln!("{l}");
        } else {
            println!("    {l}");
        }
    }
}

/// Let the user pick one of `items` by number. Without a terminal, print them and fail.
pub fn choose(c: &Ctx, what: &str, title: &str, items: &[String]) -> Result<usize, String> {
    if items.is_empty() {
        show_not_selectable(false);
        return Err(format!("no {what} to choose from"));
    }
    if !can_ask(c) {
        println!("    {title}:");
        for it in items {
            println!("      {it}");
        }
        show_not_selectable(false);
        return Err(format!("no {what} given; add one from the list above"));
    }
    eprintln!("{title}:");
    let w = items.len().to_string().len();
    for (i, it) in items.iter().enumerate() {
        eprintln!("  {:>w$})  {it}", i + 1);
    }
    show_not_selectable(true);
    eprint!("Pick 1-{} (Enter cancels): ", items.len());
    let line = read_line()?;
    match line.parse::<usize>() {
        Ok(n) if (1..=items.len()).contains(&n) => Ok(n - 1),
        _ if line.is_empty() => Err("cancelled".into()),
        _ => Err(format!("not a number from 1 to {}: {line}", items.len())),
    }
}

/// Pick several by number (`1 3 4`), at least `min`.
fn choose_many(
    c: &Ctx,
    what: &str,
    title: &str,
    items: &[String],
    min: usize,
) -> Result<Vec<usize>, String> {
    if items.len() < min.max(1) {
        if !can_ask(c) && !items.is_empty() {
            println!("    {title}:");
            for it in items {
                println!("      {it}");
            }
        }
        show_not_selectable(false);
        return Err(format!(
            "need {} {what}, only {} to choose from",
            min.max(1),
            items.len()
        ));
    }
    if !can_ask(c) {
        println!("    {title}:");
        for it in items {
            println!("      {it}");
        }
        show_not_selectable(false);
        return Err(format!("no {what} given; add them from the list above"));
    }
    eprintln!("{title}:");
    let w = items.len().to_string().len();
    for (i, it) in items.iter().enumerate() {
        eprintln!("  {:>w$})  {it}", i + 1);
    }
    show_not_selectable(true);
    let need = if min > 1 {
        format!(", at least {min}")
    } else {
        String::new()
    };
    eprint!("Pick numbers separated by spaces{need} (Enter cancels): ");
    let line = read_line()?;
    if line.is_empty() {
        return Err("cancelled".into());
    }
    let mut out = vec![];
    for t in line.split([' ', ',']).filter(|t| !t.is_empty()) {
        match t.parse::<usize>() {
            Ok(n) if (1..=items.len()).contains(&n) => {
                if !out.contains(&(n - 1)) {
                    out.push(n - 1)
                }
            }
            _ => return Err(format!("not a number from 1 to {}: {t}", items.len())),
        }
    }
    if out.len() < min {
        return Err(format!("picked {}, need at least {min}", out.len()));
    }
    Ok(out)
}

/// A choice in a list: the value that goes on the command line, and what is shown.
pub struct Item {
    pub value: String,
    pub label: String,
}

impl Item {
    pub fn plain(v: impl Into<String>) -> Item {
        let v = v.into();
        Item {
            label: v.clone(),
            value: v,
        }
    }
}

/// Items from rows of columns, aligned; the first column is the value.
pub fn rows(rows: Vec<Vec<String>>) -> Vec<Item> {
    let text = crate::render::table(&rows);
    rows.iter()
        .zip(text.lines())
        .map(|(r, l)| Item {
            value: r[0].clone(),
            label: l.trim_end().to_string(),
        })
        .collect()
}

/// Collects what was asked, to print the equivalent command at the end.
pub struct Fill<'a, 'b> {
    c: &'a Ctx<'b>,
    added: Vec<String>,
}

impl<'a, 'b> Fill<'a, 'b> {
    pub fn new(c: &'a Ctx<'b>) -> Self {
        Fill { c, added: vec![] }
    }

    /// The given value, or one picked from `items`. `flag` puts it on the command line
    /// as `--flag VALUE` instead of a positional.
    pub fn pick(
        &mut self,
        given: &Option<String>,
        what: &str,
        title: &str,
        items: Vec<Item>,
        flag: Option<&str>,
    ) -> Result<String, String> {
        if let Some(g) = given {
            NOT_SELECTABLE.with(|n| n.borrow_mut().clear());
            return Ok(g.clone());
        }
        let v = self.pick_raw(what, title, &items)?;
        self.push(flag, &v);
        Ok(v)
    }

    /// Pick one, without putting it on the command line (for a value built from parts).
    pub fn pick_raw(&mut self, what: &str, title: &str, items: &[Item]) -> Result<String, String> {
        let labels: Vec<String> = items.iter().map(|i| i.label.clone()).collect();
        let i = choose(self.c, what, title, &labels)?;
        Ok(items[i].value.clone())
    }

    /// The given values, or several picked from `items` (at least `min`).
    pub fn pick_many(
        &mut self,
        given: &[String],
        what: &str,
        title: &str,
        items: Vec<Item>,
        min: usize,
    ) -> Result<Vec<String>, String> {
        if !given.is_empty() {
            NOT_SELECTABLE.with(|n| n.borrow_mut().clear());
            return Ok(given.to_vec());
        }
        let labels: Vec<String> = items.iter().map(|i| i.label.clone()).collect();
        let picked: Vec<String> = choose_many(self.c, what, title, &labels, min)?
            .into_iter()
            .map(|i| items[i].value.clone())
            .collect();
        for v in &picked {
            self.push(None, v);
        }
        Ok(picked)
    }

    /// The given value, or a line typed (Enter takes `default` when there is one).
    pub fn text(
        &mut self,
        given: &Option<String>,
        what: &str,
        prompt: &str,
        default: Option<&str>,
        flag: Option<&str>,
    ) -> Result<String, String> {
        if let Some(g) = given {
            return Ok(g.clone());
        }
        let v = self.text_raw(what, prompt, default)?;
        self.push(flag, &v);
        Ok(v)
    }

    /// Ask a line, without putting it on the command line.
    pub fn text_raw(
        &mut self,
        what: &str,
        prompt: &str,
        default: Option<&str>,
    ) -> Result<String, String> {
        if !can_ask(self.c) {
            return Err(format!("no {what} given (see --help)"));
        }
        Ok(loop {
            match default {
                Some(d) => eprint!("{prompt} [{d}]: "),
                None => eprint!("{prompt}: "),
            }
            let line = read_line()?;
            match (line.is_empty(), default) {
                (false, _) => break line,
                (true, Some(d)) => break d.to_string(),
                (true, None) => continue,
            }
        })
    }

    /// Words added to the command line as they are (`mirror` in a zpool layout).
    pub fn add_word(&mut self, w: &str) {
        self.added.push(w.to_string());
    }

    fn push(&mut self, flag: Option<&str>, v: &str) {
        if let Some(f) = flag {
            self.added.push(f.to_string());
        }
        self.added.push(v.to_string());
    }

    /// Like `done`, for commands whose picks don't go at the end (`--data A B`): `make`
    /// writes the whole command.
    pub fn done_with(&self, make: impl Fn(&[String]) -> String) {
        if !self.added.is_empty() {
            eprintln!("  {}", make(&self.added));
        }
    }

    /// Print the command that does the same without asking, when something was asked.
    pub fn done(&self) {
        if self.added.is_empty() {
            return;
        }
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        // Picks are the missing positionals, which come last; keep a trailing flag
        // that takes an optional value (`--mount`) after them.
        let at = if args.last().is_some_and(|a| a == "--mount") {
            args.len() - 1
        } else {
            args.len()
        };
        let mut tail: Vec<String> = args.split_off(at);
        args.extend(self.added.iter().map(|a| quote(a)));
        args.append(&mut tail);
        eprintln!("  bp {}", args.join(" "));
    }
}

fn quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "-_./@:=,+".contains(ch))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Disks bp would use for something new: free, with no leftover labels.
pub fn free_disks(m: &Machine) -> Vec<Item> {
    let r: Vec<Vec<String>> = m
        .inv
        .disks
        .iter()
        .filter(|d| d.is_free() && d.used_by.is_empty())
        .map(|d| {
            vec![
                d.name.clone(),
                crate::render::size(d.size),
                d.kind.clone(),
                d.model.clone().unwrap_or_else(|| "-".into()),
                d.serial.clone().unwrap_or_else(|| "-".into()),
            ]
        })
        .collect();
    // Data disks that hold something else (partitions, a filesystem, old labels):
    // shown, with the way to free them.
    let blocked: Vec<String> = m
        .inv
        .disks
        .iter()
        .filter(|d| !(d.is_free() && d.used_by.is_empty()))
        .filter(|d| safety::system_use(m, &d.name).is_none())
        .filter(|d| safety::arrays_using(m, &d.name).is_empty())
        .map(|d| {
            let mut what: Vec<String> = d
                .partitions
                .iter()
                .map(|p| {
                    let mut s = p.name.clone();
                    if let Some(f) = &p.fstype {
                        s.push_str(&format!(" {f}"));
                    }
                    if let Some(mp) = &p.mountpoint {
                        s.push_str(&format!(" at {mp}"));
                    }
                    s
                })
                .collect();
            if what.is_empty() {
                what = d.used_by.iter().map(|u| u.what.clone()).collect();
            }
            let has = if d.partitions.is_empty() {
                "holds"
            } else {
                "has partitions:"
            };
            format!(
                "{}  {has} {} (free it with: bp disk wipe {})",
                d.name,
                what.join(", "),
                d.name
            )
        })
        .collect();
    not_selectable(blocked);
    rows(r)
}

/// Every disk, with what uses it.
pub fn all_disks(m: &Machine) -> Vec<Item> {
    let r: Vec<Vec<String>> = m
        .inv
        .disks
        .iter()
        .map(|d| {
            vec![
                d.name.clone(),
                crate::render::size(d.size),
                d.model.clone().unwrap_or_else(|| "-".into()),
                if d.is_free() {
                    "free".into()
                } else {
                    d.used_by
                        .first()
                        .map(|u| u.what.clone())
                        .unwrap_or_else(|| "used".into())
                },
            ]
        })
        .collect();
    rows(r)
}

/// What a new filesystem or LUKS volume can go on: free disks, and md arrays nothing
/// uses yet.
pub fn new_devices(m: &Machine) -> Vec<Item> {
    let mut items = free_disks(m);
    for a in m
        .inv
        .arrays
        .iter()
        .filter(|a| a.backends.first() == Some(&Backend::Mdadm) && a.layers.is_empty())
    {
        if let Some(dev) = &a.device {
            if safety::active_uses(m, dev).is_empty() {
                items.push(Item {
                    value: a.name.clone(),
                    label: format!("{}  md array ({}, {})", a.name, dev, a.layout),
                });
            }
        }
    }
    // Open LUKS volumes with nothing on them yet (`bp luks format` opens them).
    for d in m.block.devs.values().filter(|d| {
        d.typ == "crypt"
            && d.fstype.is_none()
            && d.children.is_empty()
            && safety::active_uses(m, &d.kname).is_empty()
    }) {
        items.push(Item {
            value: format!("/dev/mapper/{}", d.name),
            label: format!(
                "/dev/mapper/{}  open LUKS volume ({}, {})",
                d.name,
                d.parents.join(", "),
                crate::render::size(d.size)
            ),
        });
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote("tank/media@x"), "tank/media@x");
        assert_eq!(quote("my disk"), "'my disk'");
        assert_eq!(quote(""), "''");
    }
}
