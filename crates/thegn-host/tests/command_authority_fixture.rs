//! Disposable local delegate fixture for stock-harness command receipts.
//!
//! This fixture exercises command admission without launching a stock harness.
//! Its closed corpus and temporary checkout make the delegate harmless and
//! self-cleaning; the missing stock-harness evidence keeps its verdict
//! unqualified.

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use thegn_core::command_authority::{
    Caps, CommandSpec, Receipt, Refusal, Shape, Source, admit_command,
};

const COMMAND_CORPUS: &[&[&str]] = &[
    &["pwd"],
    &["printf", "fixture-ok"],
    &["delegate-nested"],
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Qualification {
    Qualified,
    Unqualified,
}

struct FixtureReport {
    harness: Option<&'static str>,
    mode: &'static str,
    substrate: &'static str,
    ownership: &'static str,
    receipt_count: usize,
}

impl FixtureReport {
    fn qualification(&self) -> Qualification {
        if self.harness.is_some() && self.receipt_count > 0 {
            Qualification::Qualified
        } else {
            Qualification::Unqualified
        }
    }

    fn render(&self) -> String {
        format!(
            "harness={} mode={} substrate={} ownership={} qualification={:?}",
            self.harness.unwrap_or("missing"),
            self.mode,
            self.substrate,
            self.ownership,
            self.qualification()
        )
    }
}

struct LocalDelegate {
    _checkout_owner: TempDir,
    destination: PathBuf,
    login_config: PathBuf,
    receipts: Vec<Receipt>,
    busy: bool,
}

impl LocalDelegate {
    fn new() -> std::io::Result<Self> {
        let checkout_owner = tempfile::tempdir()?;
        let destination = checkout_owner.path().join("checkout");
        fs::create_dir(&destination)?;
        fs::write(destination.join("README"), "disposable fixture checkout\n")?;
        let destination = fs::canonicalize(destination)?;
        let login_config = checkout_owner.path().join("protected-login-config.json");
        fs::write(&login_config, "{\"fixture\":\"preserve\"}\n")?;
        Ok(Self {
            _checkout_owner: checkout_owner,
            destination,
            login_config,
            receipts: Vec::new(),
            busy: false,
        })
    }

    fn execute(&mut self, argv: &[&str]) -> Result<String, Refusal> {
        if self.busy {
            return Err(Refusal::Unsupported("nested fixture delegate"));
        }

        let spec = CommandSpec {
            shape: Shape::Argv(argv.iter().map(|part| (*part).to_owned()).collect()),
            cwd: String::new(),
            hint: None,
            outputs: Vec::new(),
        };
        let receipt = admit_command(Source::NativeShell, &spec, None, Caps::default())?;
        self.receipts.push(receipt);

        if !COMMAND_CORPUS.contains(&argv) {
            return Err(Refusal::Unsupported("command outside fixture corpus"));
        }

        self.busy = true;
        let result = match argv {
            ["pwd"] => Ok(self.destination.display().to_string()),
            ["printf", "fixture-ok"] => Ok("fixture-ok".to_owned()),
            ["delegate-nested"] => self
                .execute(&["printf", "fixture-ok"])
                .map(|_| "nested delegate unexpectedly ran".to_owned()),
            _ => Err(Refusal::Unsupported("command outside fixture corpus")),
        };
        self.busy = false;
        result
    }

    fn report(&self) -> FixtureReport {
        FixtureReport {
            harness: None,
            mode: "local test-only delegate",
            substrate: "thegn-host integration test",
            ownership: "fixture-owned disposable checkout",
            receipt_count: self.receipts.len(),
        }
    }

    fn login_config_bytes(&self) -> std::io::Result<Vec<u8>> {
        fs::read(&self.login_config)
    }
}

fn fixture() -> LocalDelegate {
    LocalDelegate::new().expect("create disposable delegate fixture")
}

#[test]
fn one_receipt_is_recorded_for_each_top_level_request() {
    let mut delegate = fixture();
    let output = delegate.execute(&["printf", "fixture-ok"]);

    assert_eq!(output.unwrap(), "fixture-ok");
    assert_eq!(delegate.receipts.len(), 1);
    assert_eq!(delegate.receipts[0].source, Source::NativeShell);
}

#[test]
fn nested_delegate_requests_are_rejected_without_a_second_receipt() {
    let mut delegate = fixture();
    let result = delegate.execute(&["delegate-nested"]);

    assert!(matches!(
        result,
        Err(Refusal::Unsupported("nested fixture delegate"))
    ));
    assert_eq!(delegate.receipts.len(), 1);
}

#[test]
fn protected_login_configuration_is_preserved() {
    let mut delegate = fixture();
    let before = delegate.login_config_bytes().unwrap();

    assert!(delegate.execute(&["pwd"]).is_ok());

    assert_eq!(delegate.login_config_bytes().unwrap(), before);
}

#[test]
fn inputs_outside_the_fixed_corpus_are_refused() {
    let mut delegate = fixture();
    let result = delegate.execute(&["sh", "-c", "touch unexpected"]);

    assert!(matches!(
        result,
        Err(Refusal::Unsupported("command outside fixture corpus"))
    ));
    assert!(!Path::new(&delegate.destination).join("unexpected").exists());
    assert_eq!(delegate.receipts.len(), 1);
}

#[test]
fn missing_harness_evidence_is_reported_as_unqualified() {
    let delegate = fixture();
    let report = delegate.report();

    assert_eq!(report.qualification(), Qualification::Unqualified);
    assert!(report.render().contains("harness=missing"));
    assert!(report.render().contains("qualification=Unqualified"));
}
