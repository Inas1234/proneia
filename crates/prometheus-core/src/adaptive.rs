//! Adaptive chain length. Each model starts at `chain.initial_max` steps per
//! chain. After every `chain.window` chains the clean-chain rate decides:
//! above `grow_above` the cap grows by `grow_by` (up to `max_steps`), below
//! `shrink_below` it halves (down to 1). The learned cap is stored per model
//! id in `~/.prometheus/models.json` so later tasks start from it.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use prometheus_protocol::config::ChainConfig;
use serde::{Deserialize, Serialize};

/// What `models.json` stores for one model id.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelRecord {
    pub max_chain_len: u32,
    /// Outcomes (clean?) of chains since the last evaluation.
    #[serde(default)]
    pub recent: Vec<bool>,
    #[serde(default)]
    pub chains: u64,
    #[serde(default)]
    pub clean_chains: u64,
}

/// `models.json`: `{ "<provider:model>": ModelRecord }`.
#[derive(Debug, Clone)]
pub struct ModelsStore {
    path: PathBuf,
}

impl ModelsStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `<home>/models.json`.
    pub fn in_home(home: &Path) -> Self {
        Self::new(home.join("models.json"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_all(&self) -> BTreeMap<String, ModelRecord> {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn load(&self, model: &str) -> Option<ModelRecord> {
        self.read_all().remove(model)
    }

    /// Read-modify-write so other models' records survive; written atomically.
    pub fn save(&self, model: &str, rec: &ModelRecord) -> io::Result<()> {
        let mut all = self.read_all();
        all.insert(model.to_string(), rec.clone());
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(&all).map_err(io::Error::other)?;
        let tmp = self
            .path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapMode {
    /// Learn from clean-chain rate.
    Adaptive,
    /// `chain.adaptive = false`: stay at `initial_max`.
    Fixed,
    /// Force one step per chain, like a standard agent loop.
    Baseline,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Adjustment {
    pub from: u32,
    pub to: u32,
    pub clean_rate: f32,
}

#[derive(Debug, Clone)]
pub struct ChainLength {
    cfg: ChainConfig,
    mode: CapMode,
    cap: u32,
    recent: Vec<bool>,
    chains: u64,
    clean_chains: u64,
}

impl ChainLength {
    pub fn new(cfg: &ChainConfig, baseline: bool, stored: Option<&ModelRecord>) -> Self {
        let hard = cfg.max_steps.max(1);
        let mode = if baseline {
            CapMode::Baseline
        } else if cfg.adaptive {
            CapMode::Adaptive
        } else {
            CapMode::Fixed
        };
        let initial = cfg.initial_max.clamp(1, hard);
        let (cap, recent, chains, clean_chains) = match (mode, stored) {
            (CapMode::Baseline, _) => (1, Vec::new(), 0, 0),
            (CapMode::Fixed, _) => (initial, Vec::new(), 0, 0),
            (CapMode::Adaptive, Some(r)) if r.max_chain_len > 0 => (
                r.max_chain_len.clamp(1, hard),
                r.recent.clone(),
                r.chains,
                r.clean_chains,
            ),
            (CapMode::Adaptive, _) => (initial, Vec::new(), 0, 0),
        };
        Self {
            cfg: cfg.clone(),
            mode,
            cap,
            recent,
            chains,
            clean_chains,
        }
    }

    pub fn cap(&self) -> u32 {
        self.cap
    }

    pub fn mode(&self) -> CapMode {
        self.mode
    }

    /// Record one chain's outcome; returns the adjustment if the cap moved.
    pub fn record(&mut self, clean: bool) -> Option<Adjustment> {
        self.chains += 1;
        self.clean_chains += u64::from(clean);
        if self.mode != CapMode::Adaptive {
            return None;
        }
        self.recent.push(clean);
        let window = self.cfg.window.max(1) as usize;
        if self.recent.len() < window {
            return None;
        }
        let rate = self.recent.iter().filter(|c| **c).count() as f32 / self.recent.len() as f32;
        self.recent.clear();
        let from = self.cap;
        let to = if rate > self.cfg.grow_above {
            (from + self.cfg.grow_by).min(self.cfg.max_steps.max(1))
        } else if rate < self.cfg.shrink_below {
            (from / 2).max(1)
        } else {
            from
        };
        self.cap = to;
        (to != from).then_some(Adjustment {
            from,
            to,
            clean_rate: rate,
        })
    }

    /// Manual override (e.g. a `/chain` command). Ignored in baseline mode.
    pub fn set(&mut self, n: u32) -> Option<Adjustment> {
        if self.mode == CapMode::Baseline {
            return None;
        }
        let from = self.cap;
        self.cap = n.clamp(1, self.cfg.max_steps.max(1));
        self.recent.clear();
        let rate = if self.chains == 0 {
            0.0
        } else {
            self.clean_chains as f32 / self.chains as f32
        };
        (self.cap != from).then_some(Adjustment {
            from,
            to: self.cap,
            clean_rate: rate,
        })
    }

    /// Whether the learned state should be written to `models.json`.
    pub fn persists(&self) -> bool {
        self.mode == CapMode::Adaptive
    }

    pub fn to_record(&self) -> ModelRecord {
        ModelRecord {
            max_chain_len: self.cap,
            recent: self.recent.clone(),
            chains: self.chains,
            clean_chains: self.clean_chains,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ChainConfig {
        ChainConfig::default()
    }

    #[test]
    fn grows_and_shrinks_per_window() {
        let mut c = ChainLength::new(&cfg(), false, None);
        assert_eq!(c.cap(), 8);
        for _ in 0..4 {
            assert_eq!(c.record(true), None);
        }
        assert_eq!(
            c.record(true),
            Some(Adjustment {
                from: 8,
                to: 10,
                clean_rate: 1.0
            })
        );
        for _ in 0..5 {
            c.record(true);
        }
        assert_eq!(c.cap(), 12);
        for _ in 0..5 {
            c.record(true);
        }
        assert_eq!(c.cap(), 12, "capped at max_steps");
        // 1 of 5 clean = 20% < 40%: halve.
        let mut last = None;
        for clean in [true, false, false, false, false] {
            last = c.record(clean);
        }
        assert_eq!(
            last,
            Some(Adjustment {
                from: 12,
                to: 6,
                clean_rate: 0.2
            })
        );
        // 3 of 5 = 60%: hold.
        for clean in [true, true, true, false, false] {
            assert_eq!(c.record(clean), None);
        }
        assert_eq!(c.cap(), 6);
        for _ in 0..3 {
            for _ in 0..5 {
                c.record(false);
            }
        }
        assert_eq!(c.cap(), 1, "halves down to 1");
        for _ in 0..5 {
            c.record(false);
        }
        assert_eq!(c.cap(), 1);
        for _ in 0..5 {
            c.record(true);
        }
        assert_eq!(c.cap(), 3, "a good model climbs back from 1");
    }

    #[test]
    fn baseline_and_fixed_never_move() {
        let mut b = ChainLength::new(
            &cfg(),
            true,
            Some(&ModelRecord {
                max_chain_len: 9,
                ..Default::default()
            }),
        );
        assert_eq!(b.cap(), 1);
        for _ in 0..20 {
            assert_eq!(b.record(true), None);
        }
        assert_eq!(b.set(5), None);
        assert_eq!(b.cap(), 1);
        assert!(!b.persists());

        let mut f = ChainConfig {
            adaptive: false,
            initial_max: 4,
            ..cfg()
        };
        f.max_steps = 3;
        let mut f = ChainLength::new(&f, false, None);
        assert_eq!(f.cap(), 3, "initial clamped to max_steps");
        for _ in 0..20 {
            assert_eq!(f.record(true), None);
        }
    }

    #[test]
    fn learned_state_round_trips_through_models_json() {
        let home = tempfile::tempdir().unwrap();
        let store = ModelsStore::in_home(home.path());
        assert_eq!(store.load("m"), None);
        let mut c = ChainLength::new(&cfg(), false, None);
        for _ in 0..5 {
            c.record(false);
        }
        c.record(true);
        c.record(false);
        store.save("m", &c.to_record()).unwrap();
        store
            .save(
                "other",
                &ModelRecord {
                    max_chain_len: 2,
                    ..Default::default()
                },
            )
            .unwrap();
        let rec = store.load("m").unwrap();
        assert_eq!(rec.max_chain_len, 4);
        assert_eq!(rec.recent, vec![true, false]);
        assert_eq!(rec.chains, 7);
        let mut again = ChainLength::new(&cfg(), false, Some(&rec));
        assert_eq!(again.cap(), 4);
        // The window carries over: 3 more chains complete it (2/5 clean = hold).
        again.record(false);
        again.record(true);
        assert_eq!(again.record(false), None);
        assert_eq!(store.load("other").unwrap().max_chain_len, 2);
        // A stored cap above the hard limit is clamped.
        let big = ModelRecord {
            max_chain_len: 50,
            ..Default::default()
        };
        assert_eq!(ChainLength::new(&cfg(), false, Some(&big)).cap(), 12);
    }
}
