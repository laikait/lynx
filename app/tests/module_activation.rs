//! Which installed modules run: opt-in modules, `modules.disabled`, and the
//! switches `module:enable` and `module:disable` keep.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use lynx::{Booted, Config, Engine, ModuleContext};

fn templates() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../templates")
}

fn ledger(m: &mut ModuleContext) {
    m.version("1.2.0");
}

fn billing(m: &mut ModuleContext) {
    m.version("1.0.0").requires("Ledger", "^1.0");
}

static SPY_DECLARED: AtomicUsize = AtomicUsize::new(0);

fn spy(m: &mut ModuleContext) {
    SPY_DECLARED.fetch_add(1, Ordering::SeqCst);
    m.version("1.0.0");
}

fn runtime(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("lynx-app-modules-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    folder
}

fn boot(config: Config, runtime: Option<&PathBuf>) -> lynx::Result<Booted> {
    let mut engine = app::install(Engine::new(config, templates()))
        .opt_in("Ledger", ledger)
        .opt_in("Billing", billing)
        .opt_in("Spy", spy);
    if let Some(folder) = runtime {
        engine = engine.runtime(folder);
    }
    engine.boot()
}

fn state(booted: &Booted, id: &str) -> (bool, bool) {
    let module = booted.modules.iter().find(|m| m.id == id).unwrap();
    (module.enabled, module.opt_in)
}

#[test]
fn an_opt_in_module_stays_off_and_its_code_never_runs_until_its_flag_is_set() {
    let booted = boot(Config::default(), None).unwrap();
    assert_eq!(state(&booted, "Ledger"), (false, true));
    assert_eq!(state(&booted, "Notes"), (true, false));
    assert_eq!(SPY_DECLARED.load(Ordering::SeqCst), 0);

    let mut config = Config::default();
    config.set("Ledger.enabled", true);
    config.set("Billing.enabled", true);
    let booted = boot(config.clone(), None).unwrap();
    assert_eq!(state(&booted, "Ledger"), (true, true));
    assert_eq!(state(&booted, "Billing"), (true, true));

    // modules.disabled wins over a module's own flag.
    config.set("modules.disabled", serde_json::json!(["Ledger"]));
    let refused = boot(config, None).err().unwrap().to_string();
    assert!(
        refused.contains("Billing requires Ledger, which is disabled"),
        "{refused}"
    );
}

#[test]
fn a_switch_is_checked_before_it_is_saved_and_wins_at_the_next_boot() {
    let folder = runtime("switch");
    let booted = boot(Config::default(), Some(&folder)).unwrap();
    let activation = &booted.activation;

    let refused = activation.set("Billing", true).unwrap_err().to_string();
    assert!(
        refused.contains("cannot enable Billing: Billing requires Ledger, which is disabled"),
        "{refused}"
    );
    assert!(!folder.join(lynx::ACTIVATION_FILE).exists());

    assert_eq!(
        activation.set("Ledger", true).unwrap(),
        ("Enabled Ledger.".to_owned(), true)
    );
    assert!(activation.set("Billing", true).unwrap().1);
    let refused = activation.set("Ledger", false).unwrap_err().to_string();
    assert!(refused.contains("Billing requires Ledger"), "{refused}");

    let typo = activation.set("ledger", true).unwrap_err().to_string();
    assert!(typo.contains("Did you mean Ledger?"), "{typo}");
    assert!(activation.set("Shared", false).is_err());
    assert!(!activation.set("Shared", true).unwrap().1);

    // A switch beats modules.disabled as well as the module's own flag.
    let mut config = Config::default();
    config.set("modules.disabled", serde_json::json!(["Notes"]));
    activation.set("Notes", true).unwrap();
    let booted = boot(config, Some(&folder)).unwrap();
    assert_eq!(state(&booted, "Ledger"), (true, true));
    assert_eq!(state(&booted, "Billing"), (true, true));
    assert_eq!(state(&booted, "Notes"), (true, false));
    assert_eq!(booted.activation.switch("Ledger"), Some(true));
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn without_runtime_switches_the_file_is_ignored_and_nothing_is_saved() {
    let folder = runtime("off");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(lynx::ACTIVATION_FILE), r#"{"Ledger": true}"#).unwrap();
    let mut config = Config::default();
    config.set("modules.runtime", false);
    let booted = boot(config, Some(&folder)).unwrap();
    assert_eq!(state(&booted, "Ledger"), (false, true));
    assert!(booted.activation.set("Ledger", true).is_err());
    assert!(
        boot(Config::default(), None)
            .unwrap()
            .activation
            .set("Ledger", true)
            .is_err()
    );

    // A switch for a module that is gone does nothing; a broken file stops the boot.
    std::fs::write(folder.join(lynx::ACTIVATION_FILE), r#"{"Gone": true, "Ledger": true}"#).unwrap();
    assert_eq!(
        state(&boot(Config::default(), Some(&folder)).unwrap(), "Ledger"),
        (true, true)
    );
    std::fs::write(folder.join(lynx::ACTIVATION_FILE), "{").unwrap();
    let broken = boot(Config::default(), Some(&folder)).err().unwrap().to_string();
    assert!(broken.contains("deleting it removes every switch"), "{broken}");
    std::fs::write(folder.join(lynx::ACTIVATION_FILE), r#"{"Shared": false}"#).unwrap();
    assert!(boot(Config::default(), Some(&folder)).is_err());
    std::fs::remove_dir_all(&folder).unwrap();
}
