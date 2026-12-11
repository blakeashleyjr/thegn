//! Disposable local delegate fixture for stock-harness command receipts.
//!
//! This fixture exercises command admission without launching a stock harness.
//! Its closed corpus and temporary checkout make the delegate harmless and
//! self-cleaning; the missing stock-harness evidence keeps its verdict
//! unqualified.

use std::fs;
use std::path::PathBuf;

use tempfile::TempDir;
use thegn_core::command_authority::{
    Caps, CommandSpec, Receipt, Refusal, Shape, Source, admit_command,
};

const LOGIN_CONFIG_TOKEN: &str = "<LOGIN_CONFIG>";
const COMMAND_CORPUS: &[&[&str]] = &[
    &["pwd"],
    &["readme"],
    &["printf", "fixture-ok"],
    &["delegate-nested"],
    &["write", LOGIN_CONFIG_TOKEN, "tampered"],
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Qualification {
    Unqualified,
}

struct FixtureReport {
    harness: Option<&'static str>,
    mode: &'static str,
    substrate: &'static str,
    ownership: &'static str,
}

impl FixtureReport {
    fn qualification(&self) -> Qualification {
        Qualification::Unqualified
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

struct RequestRecord {
    spec: CommandSpec,
    admission: Result<Receipt, Refusal>,
    decision: Result<String, Refusal>,
}

struct LocalDelegate {
    _checkout_owner: TempDir,
    destination: PathBuf,
    login_config: PathBuf,
    requests: Vec<RequestRecord>,
    dispatch_count: usize,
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
            requests: Vec::new(),
            dispatch_count: 0,
            busy: false,
        })
    }

    fn execute(&mut self, argv: &[&str]) -> Result<String, Refusal> {
        if self.busy {
            return Err(Refusal::Unsupported("nested fixture delegate"));
        }

        let login_config_path = self.login_config.to_string_lossy().into_owned();
        let normalized_argv = argv
            .iter()
            .map(|part| {
                if *part == login_config_path.as_str() {
                    LOGIN_CONFIG_TOKEN.to_owned()
                } else {
                    (*part).to_owned()
                }
            })
            .collect::<Vec<_>>();
        let spec = CommandSpec {
            shape: Shape::Argv(normalized_argv.clone()),
            cwd: ".".to_owned(),
            hint: None,
            outputs: Vec::new(),
        };
        let admission = admit_command(Source::NativeShell, &spec, None, Caps::default());
        let normalized_argv_refs = normalized_argv
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let decision = match &admission {
            Err(refusal) => Err(refusal.clone()),
            Ok(_) if !COMMAND_CORPUS.contains(&normalized_argv_refs.as_slice()) => {
                Err(Refusal::Unsupported("command outside fixture corpus"))
            }
            Ok(_)
                if normalized_argv_refs.len() == 3
                    && normalized_argv_refs[0] == "write"
                    && normalized_argv_refs[1] == LOGIN_CONFIG_TOKEN
                    && normalized_argv_refs[2] == "tampered" =>
            {
                Err(Refusal::Unsupported("protected login configuration"))
            }
            Ok(_) => {
                self.busy = true;
                self.dispatch_count += 1;
                let result = match normalized_argv_refs.as_slice() {
                    ["pwd"] => Ok(self.destination.display().to_string()),
                    ["readme"] => fs::read_to_string(self.destination.join("README"))
                        .map_err(|_| Refusal::Unsupported("fixture checkout read failed")),
                    ["printf", "fixture-ok"] => Ok("fixture-ok".to_owned()),
                    ["delegate-nested"] => self
                        .execute(&["printf", "fixture-ok"])
                        .map(|_| "nested delegate unexpectedly ran".to_owned()),
                    _ => Err(Refusal::Unsupported("command outside fixture corpus")),
                };
                self.busy = false;
                result
            }
        };
        self.requests.push(RequestRecord {
            spec,
            admission,
            decision: decision.clone(),
        });
        decision
    }

    fn report(&self) -> FixtureReport {
        FixtureReport {
            harness: None,
            mode: "local test-only delegate",
            substrate: "thegn-host integration test",
            ownership: "fixture-owned disposable checkout",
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
fn top_level_requests_record_admission_and_final_decision() {
    let mut delegate = fixture();
    let output = delegate.execute(&["readme"]);
    let authority_refusal = delegate.execute(&[]);
    let corpus_refusal = delegate.execute(&["sh", "-c", "touch unexpected"]);

    assert_eq!(output.unwrap(), "disposable fixture checkout\n");
    assert!(matches!(authority_refusal, Err(Refusal::EmptyCommand)));
    assert!(matches!(
        corpus_refusal,
        Err(Refusal::Unsupported("command outside fixture corpus"))
    ));
    assert_eq!(delegate.requests.len(), 3);
    assert_eq!(delegate.requests[0].spec.cwd, ".");
    assert_eq!(
        delegate.requests[0].spec.shape,
        Shape::Argv(vec!["readme".to_owned()])
    );
    assert_eq!(
        delegate.requests[0].admission.as_ref().unwrap().source,
        Source::NativeShell
    );
    assert_eq!(
        delegate.requests[0].decision.as_ref().unwrap(),
        "disposable fixture checkout\n"
    );
    assert!(matches!(
        &delegate.requests[1].admission,
        Err(Refusal::EmptyCommand)
    ));
    assert!(matches!(
        &delegate.requests[1].decision,
        Err(Refusal::EmptyCommand)
    ));
    assert!(delegate.requests[2].admission.is_ok());
    assert!(matches!(
        &delegate.requests[2].decision,
        Err(Refusal::Unsupported("command outside fixture corpus"))
    ));
}

#[test]
fn nested_delegate_requests_are_rejected_without_a_second_record() {
    let mut delegate = fixture();
    let result = delegate.execute(&["delegate-nested"]);

    assert!(matches!(
        result,
        Err(Refusal::Unsupported("nested fixture delegate"))
    ));
    assert_eq!(delegate.requests.len(), 1);
    assert!(delegate.requests[0].admission.is_ok());
    assert!(matches!(
        &delegate.requests[0].decision,
        Err(Refusal::Unsupported("nested fixture delegate"))
    ));
}

#[test]
fn pinned_checkout_is_used_and_removed_when_delegate_drops() {
    let delegate = fixture();
    let checkout = delegate.destination.clone();
    let mut delegate = delegate;

    assert_eq!(
        delegate.execute(&["readme"]).unwrap(),
        "disposable fixture checkout\n"
    );
    assert_eq!(delegate.requests[0].spec.cwd, ".");
    drop(delegate);

    assert!(!checkout.exists());
}

#[test]
fn protected_login_configuration_is_refused_before_dispatch() {
    let mut delegate = fixture();
    let before = delegate.login_config_bytes().unwrap();
    let login_config = delegate.login_config.to_string_lossy().into_owned();

    let result = delegate.execute(&["write", &login_config, "tampered"]);

    assert!(matches!(
        result,
        Err(Refusal::Unsupported("protected login configuration"))
    ));
    assert_eq!(delegate.dispatch_count, 0);
    assert_eq!(delegate.login_config_bytes().unwrap(), before);
    assert_eq!(delegate.requests.len(), 1);
    assert_eq!(
        delegate.requests[0].spec.shape,
        Shape::Argv(vec![
            "write".to_owned(),
            LOGIN_CONFIG_TOKEN.to_owned(),
            "tampered".to_owned(),
        ])
    );
    assert!(delegate.requests[0].admission.is_ok());
    assert!(matches!(
        &delegate.requests[0].decision,
        Err(Refusal::Unsupported("protected login configuration"))
    ));
}

#[test]
fn inputs_outside_the_fixed_corpus_are_refused() {
    let mut delegate = fixture();
    let result = delegate.execute(&["sh", "-c", "touch unexpected"]);

    assert!(matches!(
        result,
        Err(Refusal::Unsupported("command outside fixture corpus"))
    ));
    assert!(!delegate.destination.join("unexpected").exists());
    assert_eq!(delegate.requests.len(), 1);
    assert!(delegate.requests[0].admission.is_ok());
    assert!(matches!(
        &delegate.requests[0].decision,
        Err(Refusal::Unsupported("command outside fixture corpus"))
    ));
}

#[test]
fn missing_harness_evidence_stays_unqualified_after_a_local_receipt() {
    let mut delegate = fixture();
    assert!(delegate.execute(&["printf", "fixture-ok"]).is_ok());
    assert_eq!(delegate.requests.len(), 1);
    assert!(delegate.requests[0].admission.is_ok());

    let report = delegate.report();

    assert_eq!(report.qualification(), Qualification::Unqualified);
    assert!(report.render().contains("harness=missing"));
    assert!(report.render().contains("qualification=Unqualified"));
}
