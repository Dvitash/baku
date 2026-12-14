//! P-FARM-7..9: defenses at the boundaries of the broker, exporter,
//! local status reader and ordinary inactive render path.
use super::farm_fixture::{COHORT, GENERATION, address, broker, peer, sequence};
use ba_commands::{
    render_export::{ASSET_OUTSIDE_ROOT, resolve_checked},
    render_plan,
};
use ba_farm::{Device, broker::Cohort};
use ba_protocol::{
    BaConfig, CommandError,
    farm::{FarmClient, Outcome, RenderLane, RunSpec},
};
use ba_supervisor::{farm, tasks};
use serde_json::{Value, json};
use std::{cell::Cell, collections::BTreeSet, fs, rc::Rc};
use tear_pbt::prelude::*;

/// P-FARM-7: a valid invitation is not authorization for an incompatible
/// renderer. A second, compatible peer makes the actual run dispatchable.
#[tear_pbt::test(profile = "pr")]
fn incompatible_profiles_and_external_dependencies_cannot_receive_work() {
    let cases = r#gen::tuple((
        r#gen::usize_range(0..=31),
        r#gen::u8_range(1..=255),
        r#gen::u8_range(0..=3),
        r#gen::alphanumeric().min_len(1).max_len(24),
    ));
    property(cases, |cx, (at, mask, kind, name)| {
        let dir = tempfile::tempdir().unwrap();
        let mut driver = broker(dir.path());
        let mut incompatible = COHORT;
        match kind {
            0 => {
                cx.collect("wrong ABI");
                incompatible.abi[at] ^= mask;
            }
            1 => {
                cx.collect("unknown ABI");
                incompatible.abi = [0; 32];
            }
            2 => {
                cx.collect("wrong profile");
                incompatible.profile[at] ^= mask;
            }
            _ => {
                cx.collect("pinned CPU");
                incompatible = Cohort {
                    device: Device::Metal,
                    ..COHORT
                };
            }
        }
        let mut other = peer(1, incompatible);
        let mut compatible = peer(2, COHORT);
        let home = driver.home.clone();
        for (participant, accept) in [(&mut other, false), (&mut compatible, true)] {
            let invite = home
                .host(participant.id, GENERATION, address(home.id()))
                .unwrap()
                .unwrap();
            assert_eq!(
                driver.connect(participant, Some(&invite.encode())).unwrap(),
                accept
            );
            assert_eq!(home.ready(GENERATION, Device::Cpu), accept);
            if !accept {
                assert_eq!(home.snapshot()["reason"], "abi_mismatch");
                assert_eq!(home.snapshot()["jobs"], json!([]));
            }
        }
        let run = home
            .start(sequence(vec![-2, 0, 2, 4]), GENERATION, vec![9; 100])
            .unwrap()
            .unwrap();
        assert!(
            driver.offer(other).is_err(),
            "P-FARM-7: mismatched worker got an offer"
        );
        assert!(
            driver.offer(compatible).unwrap().is_some(),
            "control must get an offer"
        );
        assert_eq!(home.snapshot()["jobs"][0]["input_bytes_sent"], 0);
        drop(run);

        // Exercise the exporter's own owner-relative resolver. A prefix
        // collision and an escape through the actual owner's parent differ
        // from a valid path under the sibling 'packed' directory.
        let project = dir.path().join("project");
        let base = project.join("scenes").join("shot.blend");
        let inside = format!("//../packed/{name}.png");
        let outside = dir.path().join("project-copy").join(&name);
        assert_eq!(
            resolve_checked(&inside, &base, Some(&project)).unwrap(),
            project.join("packed").join(format!("{name}.png"))
        );
        for (path, allowed) in [
            (inside.clone(), None),
            (format!("//../../{name}.png"), Some(project.as_path())),
            (
                outside.to_str().unwrap().to_owned(),
                Some(project.as_path()),
            ),
        ] {
            let reason = resolve_checked(&path, &base, allowed).unwrap_err();
            assert_eq!(reason, ASSET_OUTSIDE_ROOT, "P-FARM-7: {path}");
            home.local_only(reason);
            assert_eq!(home.snapshot()["reason"], "asset_outside_root");
        }
        assert!(
            !project.exists(),
            "lexical admission must not materialize inputs"
        );
    })
    .seed(0x4641_524d_0007)
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-FARM-7")
    .title("unknown ABI, wrong device and external assets fail before disclosure")
    .check();
}

/// P-FARM-8: bounded sanitized snapshots; the MCP projection never makes
/// two worker identities ambiguous and is consistent with job lane IDs.
#[tear_pbt::test(profile = "pr")]
fn bounded_private_status() {
    let cases = r#gen::tuple((
        r#gen::usize_range(2..=80),
        r#gen::usize_range(0..=96),
        r#gen::usize_range(1..=340),
        r#gen::u64_range(1..=u64::MAX),
    ));
    property(cases, |cx, (count, frames, chars, epoch)| {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let ids: Vec<_> = (0..count)
            .map(|i| format!("abcdef0123{i:02x}{}", "c".repeat(52)))
            .collect();
        let workers: Vec<_> = ids
            .iter()
            .map(|id| {
                json!({"id": id, "state":"idle",
            "TiCkEt":"sensitive", "leased": (0..frames).collect::<Vec<_>>(),
            "details":{"private_key":"sensitive","socket_path":"sensitive"}})
            })
            .collect();
        let job = json!({"session":"shot","lanes":[{"id":ids[1],"token":"sensitive"}]});
        let value = json!({
            "role":"home","epoch":epoch,"reason": "Ω\n\u{1b}".repeat(chars),
            "workers":workers, "jobs":[job], "secret":"sensitive"
        });
        farm::publish(root, &value).unwrap();
        let path = root.join("farm/status.json");
        let published = fs::read(&path).unwrap();
        assert!(published.len() <= farm::SNAPSHOT_MAX_BYTES);
        assert!(!String::from_utf8_lossy(&published).contains("sensitive"));
        let full = farm::snapshot(root, true).unwrap();
        let short = farm::snapshot(root, false).unwrap();
        assert_eq!(full["epoch"], epoch);
        assert_eq!(full["reason"], "Ω".repeat(chars.min(256)));
        let rows = full["workers"].as_array().unwrap();
        assert_eq!(rows.len(), count.min(64));
        let mut prefixes = BTreeSet::new();
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row["id"], ids[index]);
            assert_eq!(row["leased"].as_array().unwrap().len(), frames.min(64));
            let prefix = short["workers"][index]["id"].as_str().unwrap();
            assert!((8..64).contains(&prefix.len()) && ids[index].starts_with(prefix));
            assert!(prefixes.insert(prefix), "P-FARM-8: ambiguous peer");
        }
        assert_eq!(
            short["jobs"][0]["lanes"][0]["id"],
            short["workers"][1]["id"]
        );
        cx.collect(if count > 64 { "truncated" } else { "fits" });
        // Overflow and malformed updates must leave the last complete file
        // intact. Aging is deterministic; no wall-clock deadline or sleep.
        let large = json!({"session":"shot","items":vec!["x".repeat(256); 64]});
        assert!(farm::publish(root, &json!({"role":"home","jobs":vec![large; 5]})).is_err());
        assert!(farm::publish(root, &json!({"role":"worker","workers":[{}]})).is_err());
        assert_eq!(fs::read(&path).unwrap(), published);
        let mut old: Value = serde_json::from_slice(&published).unwrap();
        old["published_at_ms"] = 0.into();
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(farm::snapshot(root, true).unwrap()["stale"], true);
        fs::write(&path, vec![b' '; farm::SNAPSHOT_MAX_BYTES + 1]).unwrap();
        assert!(farm::snapshot(root, false).is_none());
    })
    .seed(0x4641_524d_0008)
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-FARM-8")
    .title("status is bounded, atomic and secret-free, with unique MCP prefixes")
    .check();
}

struct Tripwire(Rc<Cell<u32>>);

impl FarmClient for Tripwire {
    fn available(&self, _: &str) -> bool {
        self.0.set(self.0.get() + 1);
        false
    }
    fn local_only(&self, _: &str, _: &'static str) {
        panic!("P-FARM-9: inactive status write");
    }
    fn run(&self, _: &RunSpec, _: &[u8], _: &mut dyn RenderLane) -> Result<Outcome, CommandError> {
        panic!("P-FARM-9: inactive dispatch");
    }
}

struct Uninstall;
impl Drop for Uninstall {
    fn drop(&mut self) {
        render_plan::install(None);
    }
}

/// P-FARM-9: count broker calls, not microseconds. Even a leftover status
/// file and an installed client must be invisible with an inactive mesh.
#[tear_pbt::test(profile = "pr")]
fn inactive_farm_is_lazy() {
    let cases = r#gen::tuple((
        r#gen::alphanumeric().min_len(1).max_len(32),
        r#gen::u32_range(1..=64),
        r#gen::bool(),
    ));
    property(cases, |_, (session, attempts, full)| {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut cfg = BaConfig {
            gpu_slot_prefix: Some(root.join("admission/gpu")),
            gpu_slots: 0,
            ..Default::default()
        };
        assert!(!cfg.farm);
        assert!(!render_plan::active(&cfg, &session));
        let calls = Rc::new(Cell::new(0));
        let _reset = Uninstall;
        render_plan::install(Some(Box::new(Tripwire(calls.clone()))));
        for _ in 0..attempts {
            assert!(!render_plan::active(&cfg, &session));
        }
        assert_eq!(calls.get(), 0, "P-FARM-9: probed a disabled mesh");
        assert!(
            tasks::status_with(root, &cfg, full)
                .unwrap()
                .get("farm")
                .is_none()
        );
        assert!(
            !root.join("farm").exists(),
            "P-FARM-9: created a broker root"
        );
        farm::publish(root, &json!({"role":"home","workers":[],"jobs":[]})).unwrap();
        assert!(
            tasks::status_with(root, &cfg, full)
                .unwrap()
                .get("farm")
                .is_none()
        );
        cfg.farm = true;
        assert!(!render_plan::active(&cfg, &session));
        assert_eq!(calls.get(), 1, "positive control did not reach the client");
        assert_eq!(
            tasks::status_with(root, &cfg, full).unwrap()["farm"]["role"],
            "home"
        );
    })
    .seed(0x4641_524d_0009)
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-FARM-9")
    .title("inactive rendering makes zero farm calls and ignores stale broker state")
    .check();
}
