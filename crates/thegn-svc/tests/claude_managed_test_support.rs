#![cfg(feature = "test-support")]

use thegn_svc::claude_managed::fake::FakeApi;
use thegn_svc::claude_managed::{Credential, client::ListQuery};

#[tokio::test]
async fn downstream_test_target_can_use_managed_agents_fake() {
    let fake = FakeApi::start().await;
    let client = fake.client(Credential::api_key("test-key"));
    let page = client
        .list_environments(&ListQuery::default())
        .await
        .unwrap();
    assert!(page.data.is_empty());
}
