//! Blind acceptance (tenant-byok-providers, 租戶 Key 失效 / design D7): the
//! user-facing text of credential failures depends on whose credentials the
//! run used.

use std::time::Duration;

use agents_agent_loop::{RunOutcome, RunResult};
use agents_model::ProviderError;
use agents_store::CredentialSource;
use agentsd::messages;

const KEY: &str = "sk-test-FAKE-0123456789abcdef";

fn text(result: RunResult, source: Option<CredentialSource>) -> String {
    let outcome = RunOutcome {
        result,
        conversation_id: None,
        context_lost: false,
        model_calls: 1,
        credential_source: source,
    };
    messages::outcome_text(&outcome, Duration::from_secs(600))
}

/// Key 被撤銷: the user hears that the workspace's API key is invalid.
#[test]
fn tenant_key_auth_failure_says_workspace_key_invalid() {
    let t = text(
        RunResult::ProviderError(ProviderError::Auth(format!("bad key {KEY}"))),
        Some(CredentialSource::Tenant),
    );
    assert_eq!(t, messages::TENANT_KEY_INVALID);
    let lower = t.to_lowercase();
    assert!(lower.contains("workspace") && lower.contains("key") && lower.contains("invalid"));
    assert!(!t.contains(KEY));
}

/// 錯誤訊息: the platform's own credentials failing says the platform is
/// misconfigured, not the workspace key.
#[test]
fn platform_auth_failure_says_platform_misconfigured() {
    let t = text(
        RunResult::ProviderError(ProviderError::Auth("401".into())),
        Some(CredentialSource::Platform),
    );
    assert_eq!(t, messages::PROVIDER_MISCONFIGURED);
    assert_ne!(t, messages::TENANT_KEY_INVALID);
}

/// 租戶的 provider 帳戶額度用盡: distinct from the platform's account quota and
/// from the tenant's monthly quota.
#[test]
fn tenant_key_quota_text_differs_from_platform_quota_texts() {
    let quota =
        || RunResult::ProviderError(ProviderError::QuotaExhausted("insufficient_quota".into()));
    let tenant = text(quota(), Some(CredentialSource::Tenant));
    let platform = text(quota(), Some(CredentialSource::Platform));
    let monthly = text(
        RunResult::QuotaExhausted {
            text: String::new(),
        },
        Some(CredentialSource::Platform),
    );
    assert_eq!(tenant, messages::TENANT_KEY_QUOTA_EXHAUSTED);
    assert!(tenant.to_lowercase().contains("workspace"));
    assert_ne!(tenant, platform);
    assert_ne!(tenant, monthly);
    assert_ne!(platform, monthly);
}

/// 兩邊都沒有 OpenAI 憑證: the model is reported unavailable.
#[test]
fn unavailable_model_text() {
    let t = text(
        RunResult::ModelUnavailable {
            model: "gpt-6.1-sol".into(),
        },
        None,
    );
    assert_eq!(t, messages::MODEL_NOT_AVAILABLE);
    assert!(t.to_lowercase().contains("unavailable"));
}
