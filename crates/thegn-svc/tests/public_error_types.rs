//! Public service error types implement `Error + Send + Sync + 'static`.

use std::error::Error;

fn assert_error<E: Error + Send + Sync + 'static>() {}

#[test]
fn public_error_types_implement_std_error() {
    assert_error::<thegn_svc::calendar::CalendarError>();
    assert_error::<thegn_svc::plugin::PluginError>();
}
