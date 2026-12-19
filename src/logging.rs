//! The bridge's logger: env_logger, with module levels the operator can change
//! while the bridge runs (`zigbee-matter --log MODULE=LEVEL STATE_DIR`), so a
//! debug trace of one module needs no restart and goes back as easily.
use anyhow::{Result, ensure};
use std::{
    collections::BTreeMap,
    sync::{Mutex, OnceLock, RwLock},
};

/// What the bridge logs unless RUST_LOG says otherwise: errors, the
/// per-frame and per-command timings (without them a slow scene can't be
/// told apart from a slow mesh), the hourly statistics digest, and Matter
/// warnings such as a refused NOC (without them a failed commissioning
/// leaves no trace).
pub const DEFAULT: &str = "error,weft_node=warn,latency=info,stats=info";

struct Switchable {
    logger: RwLock<env_logger::Logger>,
    /// The filter the bridge started with.
    base: String,
    /// Levels set since, by module.
    overrides: Mutex<BTreeMap<String, String>>,
}

static LOGGER: OnceLock<Switchable> = OnceLock::new();

fn build(filters: &str) -> env_logger::Logger {
    env_logger::Builder::new().parse_filters(filters).build()
}

impl log::Log for Switchable {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        self.logger.read().unwrap().enabled(metadata)
    }
    fn log(&self, record: &log::Record<'_>) {
        self.logger.read().unwrap().log(record)
    }
    fn flush(&self) {
        self.logger.read().unwrap().flush()
    }
}

/// Install the logger: RUST_LOG if set, else [`DEFAULT`].
pub fn init() {
    let base = std::env::var("RUST_LOG").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| DEFAULT.to_owned());
    let logger = build(&base);
    let max = logger.filter();
    let switchable = LOGGER.get_or_init(|| Switchable { logger: RwLock::new(logger), base, overrides: Mutex::new(BTreeMap::new()) });
    if log::set_logger(switchable).is_ok() {
        log::set_max_level(max);
    }
}

/// Apply `MODULE=LEVEL`, or `MODULE=default` to return the module to the
/// level it started with. Returns the filter now in force.
pub fn set(spec: &str) -> Result<String> {
    let switchable = LOGGER.get().ok_or_else(|| anyhow::anyhow!("the logger is not installed"))?;
    let (module, level) = spec.trim().split_once('=').ok_or_else(|| anyhow::anyhow!("expected MODULE=LEVEL, such as rs_matter_im=debug"))?;
    let (module, level) = (module.trim(), level.trim().to_ascii_lowercase());
    ensure!(
        !module.is_empty() && module.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':'),
        "not a module path: {module:?}"
    );
    let mut overrides = switchable.overrides.lock().unwrap();
    if level == "default" {
        overrides.remove(module);
    } else {
        ensure!(level.parse::<log::LevelFilter>().is_ok(), "not a level: {level:?} (off, error, warn, info, debug, trace or default)");
        overrides.insert(module.to_owned(), level);
    }
    let filters = std::iter::once(switchable.base.clone())
        .chain(overrides.iter().map(|(module, level)| format!("{module}={level}")))
        .collect::<Vec<_>>()
        .join(",");
    let logger = build(&filters);
    let max = logger.filter();
    *switchable.logger.write().unwrap() = logger;
    log::set_max_level(max);
    Ok(filters)
}
