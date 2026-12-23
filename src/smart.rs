//! SMART summary from `smartctl -j` (smartmontools 7.0+).

use serde::Serialize;
use serde_json::Value;

use crate::host::Host;

#[derive(Debug, Clone, Serialize)]
pub struct SelfTest {
    /// `short`, `long`, `conveyance`, ...
    pub kind: String,
    pub passed: bool,
    /// The disk's words, e.g. `Completed without error`.
    pub status: String,
    pub hours_ago: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Smart {
    /// Overall self-assessment. `None` when SMART isn't available.
    pub passed: Option<bool>,
    pub temperature_c: Option<i64>,
    pub power_on_hours: Option<u64>,
    pub reallocated_sectors: Option<u64>,
    pub pending_sectors: Option<u64>,
    pub offline_uncorrectable: Option<u64>,
    /// NVMe media errors.
    pub media_errors: Option<u64>,
    /// NVMe wear, percent of rated life used.
    pub percentage_used: Option<u64>,
    /// Most recent self-test in the disk's log.
    pub last_test: Option<SelfTest>,
    /// Hours since the most recent extended (long) self-test, by the disk's clock.
    pub last_long_test_hours_ago: Option<u64>,
    /// A self-test running now: percent done.
    pub test_running: Option<u8>,
    /// The disk's estimate of how long tests take, in minutes.
    pub short_minutes: Option<u64>,
    pub long_minutes: Option<u64>,
    /// Why SMART is unavailable, when it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
}

pub fn read(host: &dyn Host, disk: &str) -> Smart {
    let path = format!("/dev/{disk}");
    let Some(o) = host.run_root(&[
        "smartctl", "-j", "-H", "-A", "-i", "-c", "-l", "selftest", &path,
    ]) else {
        return Smart {
            unavailable: Some("smartctl not installed (smartmontools)".into()),
            ..Default::default()
        };
    };
    // smartctl's exit code is a bit mask that is non-zero for many healthy disks, so
    // go by the JSON instead.
    parse(&o.stdout).unwrap_or_else(|| Smart {
        unavailable: Some(
            o.stderr
                .lines()
                .next()
                .filter(|l| !l.is_empty())
                .unwrap_or("smartctl gave no data (needs root?)")
                .to_string(),
        ),
        ..Default::default()
    })
}

pub fn parse(json: &str) -> Option<Smart> {
    let v: Value = serde_json::from_str(json).ok()?;
    let mut s = Smart {
        passed: v.pointer("/smart_status/passed").and_then(|x| x.as_bool()),
        temperature_c: v.pointer("/temperature/current").and_then(|x| x.as_i64()),
        power_on_hours: v.pointer("/power_on_time/hours").and_then(|x| x.as_u64()),
        ..Default::default()
    };
    if let Some(table) = v
        .pointer("/ata_smart_attributes/table")
        .and_then(|x| x.as_array())
    {
        let raw = |id: u64| {
            table
                .iter()
                .find(|a| a.get("id").and_then(|x| x.as_u64()) == Some(id))
                .and_then(|a| a.pointer("/raw/value"))
                .and_then(|x| x.as_u64())
        };
        s.reallocated_sectors = raw(5);
        s.pending_sectors = raw(197);
        s.offline_uncorrectable = raw(198);
    }
    if let Some(n) = v.get("nvme_smart_health_information_log") {
        s.media_errors = n.get("media_errors").and_then(|x| x.as_u64());
        s.percentage_used = n.get("percentage_used").and_then(|x| x.as_u64());
    }
    read_selftests(&v, &mut s);
    if s.passed.is_none() && s.temperature_c.is_none() && s.power_on_hours.is_none() {
        let msg = v
            .pointer("/smartctl/messages/0/string")
            .and_then(|x| x.as_str())
            .unwrap_or("no SMART data")
            .to_string();
        s.unavailable = Some(msg);
    }
    Some(s)
}

fn kind_word(s: &str) -> String {
    let l = s.to_lowercase();
    if l.contains("extended") || l.contains("long") {
        "long".into()
    } else if l.contains("short") {
        "short".into()
    } else if l.contains("conveyance") {
        "conveyance".into()
    } else {
        l
    }
}

fn read_selftests(v: &Value, s: &mut Smart) {
    let poh = s.power_on_hours;
    let ago = |h: Option<u64>| match (poh, h) {
        (Some(p), Some(h)) if p >= h => Some(p - h),
        _ => None,
    };
    let mut tests: Vec<SelfTest> = vec![];
    if let Some(t) = v
        .pointer("/ata_smart_self_test_log/standard/table")
        .and_then(|x| x.as_array())
    {
        for e in t {
            tests.push(SelfTest {
                kind: kind_word(
                    e.pointer("/type/string")
                        .and_then(|x| x.as_str())
                        .unwrap_or(""),
                ),
                passed: e
                    .pointer("/status/passed")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false),
                status: e
                    .pointer("/status/string")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                hours_ago: ago(e.get("lifetime_hours").and_then(|x| x.as_u64())),
            });
        }
    }
    if let Some(t) = v
        .pointer("/nvme_self_test_log/table")
        .and_then(|x| x.as_array())
    {
        for e in t {
            let result = e
                .pointer("/self_test_result/value")
                .and_then(|x| x.as_u64())
                .unwrap_or(15);
            tests.push(SelfTest {
                kind: kind_word(
                    e.pointer("/self_test_code/string")
                        .and_then(|x| x.as_str())
                        .unwrap_or(""),
                ),
                passed: result == 0,
                status: e
                    .pointer("/self_test_result/string")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                hours_ago: ago(e.get("power_on_hours").and_then(|x| x.as_u64())),
            });
        }
    }
    // Aborted/interrupted entries aren't verdicts on the disk; skip them for "last test".
    let verdict = |t: &&SelfTest| {
        let l = t.status.to_lowercase();
        !(l.contains("abort") || l.contains("interrupt") || l.contains("in progress"))
    };
    s.last_test = tests.iter().find(verdict).cloned();
    s.last_long_test_hours_ago = tests
        .iter()
        .filter(verdict)
        .find(|t| t.kind == "long")
        .and_then(|t| t.hours_ago);

    if let Some(st) = v.pointer("/ata_smart_data/self_test/status") {
        if let Some(rem) = st.get("remaining_percent").and_then(|x| x.as_u64()) {
            s.test_running = Some(100u64.saturating_sub(rem) as u8);
        }
    }
    if let Some(op) = v
        .pointer("/nvme_self_test_log/current_self_test_operation/value")
        .and_then(|x| x.as_u64())
    {
        if op != 0 {
            let pct = v
                .pointer("/nvme_self_test_log/current_self_test_completion_percent")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            s.test_running = Some(pct.min(100) as u8);
        }
    }
    s.short_minutes = v
        .pointer("/ata_smart_data/self_test/polling_minutes/short")
        .and_then(|x| x.as_u64());
    s.long_minutes = v
        .pointer("/ata_smart_data/self_test/polling_minutes/extended")
        .and_then(|x| x.as_u64());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ata() {
        let s = parse(r#"{"smart_status":{"passed":true},"temperature":{"current":34},"power_on_time":{"hours":1200},
            "ata_smart_attributes":{"table":[{"id":5,"raw":{"value":0}},{"id":197,"raw":{"value":8}}]}}"#)
        .unwrap();
        assert_eq!(s.passed, Some(true));
        assert_eq!(s.pending_sectors, Some(8));
        assert_eq!(s.reallocated_sectors, Some(0));
        assert!(s.unavailable.is_none());
    }

    #[test]
    fn selftest_log() {
        let s = parse(r#"{"smart_status":{"passed":true},"power_on_time":{"hours":1000},
            "ata_smart_data":{"self_test":{"status":{"value":249,"string":"in progress","remaining_percent":70},
              "polling_minutes":{"short":2,"extended":480}}},
            "ata_smart_self_test_log":{"standard":{"table":[
              {"type":{"string":"Short offline"},"status":{"string":"Aborted by host","passed":false},"lifetime_hours":999},
              {"type":{"string":"Short offline"},"status":{"string":"Completed without error","passed":true},"lifetime_hours":990},
              {"type":{"string":"Extended offline"},"status":{"string":"Completed without error","passed":true},"lifetime_hours":500}]}}}"#)
        .unwrap();
        let t = s.last_test.unwrap();
        assert_eq!(
            (t.kind.as_str(), t.passed, t.hours_ago),
            ("short", true, Some(10))
        );
        assert_eq!(s.last_long_test_hours_ago, Some(500));
        assert_eq!(s.test_running, Some(30));
        assert_eq!(s.long_minutes, Some(480));
    }

    #[test]
    fn nvme_selftest() {
        let s = parse(r#"{"smart_status":{"passed":true},"power_on_time":{"hours":50},
            "nvme_self_test_log":{"current_self_test_operation":{"value":1},"current_self_test_completion_percent":40,
              "table":[{"self_test_code":{"string":"Extended"},"self_test_result":{"value":7,"string":"Completed: failed segments"},"power_on_hours":48}]}}"#)
        .unwrap();
        let t = s.last_test.unwrap();
        assert!(!t.passed);
        assert_eq!(t.kind, "long");
        assert_eq!(s.test_running, Some(40));
    }

    #[test]
    fn usb_bridge() {
        let s = parse(r#"{"smartctl":{"messages":[{"string":"/dev/sdz: Unknown USB bridge","severity":"error"}]}}"#).unwrap();
        assert_eq!(
            s.unavailable.as_deref(),
            Some("/dev/sdz: Unknown USB bridge")
        );
    }
}
