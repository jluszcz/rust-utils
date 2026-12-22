//! Amazon Bedrock text generation via the Converse API.
//!
//! This is deliberately the plumbing only: prompt construction and cleanup of
//! the model's reply stay with the caller, because those are exactly the parts
//! that differ between applications.

use crate::aws;
use anyhow::{Result, anyhow};
use aws_config::SdkConfig;
use aws_sdk_bedrockruntime::Client;
use aws_sdk_bedrockruntime::config::ProvideCredentials;
use aws_sdk_bedrockruntime::types::{ContentBlock, ConversationRole, ConverseOutput, Message};
use log::{debug, warn};
use std::env;
use std::future::Future;
use std::time::Duration;

/// Environment variable naming the model to invoke. The `lambda-utils`
/// Terraform module sets it on every function with Bedrock, so a deployed
/// Lambda never reads [`MODEL_ID_PARAMETER`] itself.
pub const MODEL_ID_VAR: &str = "BEDROCK_MODEL_ID";

/// SSM parameter holding the account's shared model, read when
/// [`MODEL_ID_VAR`] is unset, as on a developer's machine.
///
/// Created by the AmazonWebServices repo and read by `lambda-utils` too, so the
/// model is chosen in one place. Rename it in all three or none.
pub const MODEL_ID_PARAMETER: &str = "/bedrock/model-id";

/// Bound on reading [`MODEL_ID_PARAMETER`]. Construction isn't covered by
/// [`BedrockClient::generate_with_timeout`]'s budget, and without credentials
/// the SDK's credential chain alone can take seconds to give up.
const MODEL_ID_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// A Bedrock Converse client bound to one model.
#[derive(Debug, Clone)]
pub struct BedrockClient {
    client: Client,
    /// `None` when no model could be resolved; every call then fails, which
    /// callers already handle by falling back to their non-AI path.
    model_id: Option<String>,
}

impl BedrockClient {
    /// Builds a client from the ambient AWS configuration.
    ///
    /// Credential and connectivity problems surface later as per-call errors,
    /// which suits callers that already fall back to a non-AI path when
    /// generation fails. Without [`MODEL_ID_VAR`], construction reads
    /// [`MODEL_ID_PARAMETER`] first, bounded by a short timeout so a host
    /// without credentials or network isn't held up for long. Callers that
    /// would rather not construct the client at all want
    /// [`from_env_if_credentialed`](Self::from_env_if_credentialed).
    pub async fn from_env() -> Self {
        Self::new(&aws::config(None).await).await
    }

    /// [`from_env`](Self::from_env), but `None` when AWS credentials aren't
    /// configured.
    ///
    /// For binaries that run both credentialed (deployed) and not (on a
    /// developer's machine), where the uncredentialed case is ordinary rather
    /// than an error worth reporting.
    pub async fn from_env_if_credentialed() -> Option<Self> {
        let config = aws::config(None).await;

        if !is_credentialed(&config).await {
            return None;
        }

        Some(Self::new(&config).await)
    }

    /// Builds a client from an already-loaded [`SdkConfig`].
    ///
    /// The model is [`MODEL_ID_VAR`] when set, and otherwise read from
    /// [`MODEL_ID_PARAMETER`] with `config`'s credentials and region. Failing
    /// that, the client is still built, and every call reports why.
    pub async fn new(config: &SdkConfig) -> Self {
        let model_id = resolve_model_id(env::var(MODEL_ID_VAR).ok(), || async {
            tokio::time::timeout(
                MODEL_ID_READ_TIMEOUT,
                crate::ssm::parameter_value(&aws_sdk_ssm::Client::new(config), MODEL_ID_PARAMETER),
            )
            .await
            .map_err(|_| anyhow!("timed out after {MODEL_ID_READ_TIMEOUT:?}"))?
        })
        .await;

        Self {
            client: Client::new(config),
            model_id,
        }
    }

    /// The model this client sends to, or `None` when none could be resolved.
    pub fn model_id(&self) -> Option<&str> {
        self.model_id.as_deref()
    }

    /// Sends `prompt` as a single user turn and returns the model's reply
    /// verbatim — untrimmed, so callers own the cleanup.
    pub async fn generate(&self, prompt: &str) -> Result<String> {
        let model_id = self.model_id.as_deref().ok_or_else(|| {
            anyhow!("No Bedrock model: {MODEL_ID_VAR} is unset and {MODEL_ID_PARAMETER} couldn't be read")
        })?;

        let message = Message::builder()
            .role(ConversationRole::User)
            .content(ContentBlock::Text(prompt.to_string()))
            .build()?;

        let response = self
            .client
            .converse()
            .model_id(model_id)
            .messages(message)
            .send()
            .await?;

        let text = extract_text(response.output())?;
        debug!("Bedrock response ({} chars)", text.len());

        Ok(text)
    }

    /// [`generate`](Self::generate) abandoned after `timeout`.
    ///
    /// For callers on a deadline of their own — a service or Lambda that still has to
    /// render a response — where a slow model should lose to the fallback
    /// rather than blow the budget.
    pub async fn generate_with_timeout(&self, prompt: &str, timeout: Duration) -> Result<String> {
        with_timeout(timeout, self.generate(prompt)).await
    }
}

/// Whether `config` can actually produce credentials.
///
/// Split out from [`BedrockClient::from_env_if_credentialed`] so the decision
/// is testable against a hand-built [`SdkConfig`] — resolving the real
/// credential chain in a test would depend on the machine running it.
async fn is_credentialed(config: &SdkConfig) -> bool {
    let Some(provider) = config.credentials_provider() else {
        debug!("No AWS credentials provider configured; skipping Bedrock");
        return false;
    };

    if let Err(e) = provider.provide_credentials().await {
        debug!("AWS credentials unavailable; skipping Bedrock: {e}");
        return false;
    }

    true
}

/// `override_id` if set, else whatever `shared` reads; `shared` isn't called
/// when there's an override, so a deployed Lambda makes no SSM request.
///
/// Both are trimmed, and a blank one counts as unset: Bedrock would reject it
/// with a validation error that doesn't say where the ID came from.
async fn resolve_model_id<F, Fut>(override_id: Option<String>, shared: F) -> Option<String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<String>>,
{
    if let Some(model_id) = override_id.as_deref().and_then(non_blank) {
        return Some(model_id);
    }

    match shared().await {
        Ok(model_id) => {
            let model_id = non_blank(&model_id);
            if model_id.is_none() {
                warn!(
                    "No Bedrock model: {MODEL_ID_VAR} is unset and {MODEL_ID_PARAMETER} is blank"
                );
            }
            model_id
        }
        Err(e) => {
            warn!(
                "No Bedrock model: {MODEL_ID_VAR} is unset and {MODEL_ID_PARAMETER} couldn't be read: {e:#}"
            );
            None
        }
    }
}

fn non_blank(model_id: &str) -> Option<String> {
    let model_id = model_id.trim();
    (!model_id.is_empty()).then(|| model_id.to_owned())
}

/// The first text block of the reply.
///
/// Not simply the first block: models that think by default (Claude Haiku 5.5
/// among them) lead with a reasoning block, even when its text is omitted.
fn extract_text(output: Option<&ConverseOutput>) -> Result<String> {
    output
        .and_then(|o| o.as_message().ok())
        .and_then(|m| m.content().iter().find_map(|b| b.as_text().ok()))
        .map(String::to_owned)
        .ok_or_else(|| anyhow!("Unexpected Bedrock response structure"))
}

async fn with_timeout<F, T>(timeout: Duration, future: F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| anyhow!("Bedrock request timed out after {timeout:?}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_credential_types::provider;
    use aws_credential_types::provider::error::CredentialsError;
    use aws_sdk_bedrockruntime::config::{Credentials, SharedCredentialsProvider};
    use aws_sdk_bedrockruntime::types::{
        CachePointBlock, CachePointType, ContentBlock, ConversationRole, ConverseOutput, Message,
        ReasoningContentBlock, ReasoningTextBlock,
    };

    fn message_output(blocks: Vec<ContentBlock>) -> ConverseOutput {
        let mut message = Message::builder().role(ConversationRole::Assistant);
        for block in blocks {
            message = message.content(block);
        }
        ConverseOutput::Message(message.build().expect("message builds"))
    }

    #[tokio::test]
    async fn test_resolve_model_id_prefers_the_override_without_reading_the_shared_one() {
        let model_id = resolve_model_id(Some("anthropic.claude".to_string()), || async {
            panic!("the shared model must not be read when overridden")
        })
        .await;

        assert_eq!(model_id.as_deref(), Some("anthropic.claude"));
    }

    #[tokio::test]
    async fn test_resolve_model_id_falls_back_to_the_shared_model() {
        let model_id =
            resolve_model_id(None, || async { Ok("us.anthropic.shared".to_string()) }).await;

        assert_eq!(model_id.as_deref(), Some("us.anthropic.shared"));
    }

    #[tokio::test]
    async fn test_resolve_model_id_treats_a_blank_override_as_unset() {
        let model_id = resolve_model_id(Some(" ".to_string()), || async {
            Ok("us.anthropic.shared".to_string())
        })
        .await;

        assert_eq!(model_id.as_deref(), Some("us.anthropic.shared"));
    }

    #[tokio::test]
    async fn test_resolve_model_id_trims_the_shared_model() {
        let model_id =
            resolve_model_id(None, || async { Ok("us.anthropic.shared\n".to_string()) }).await;

        assert_eq!(model_id.as_deref(), Some("us.anthropic.shared"));
    }

    #[tokio::test]
    async fn test_resolve_model_id_is_none_when_the_shared_model_is_blank() {
        let model_id = resolve_model_id(None, || async { Ok(String::new()) }).await;

        assert_eq!(model_id, None);
    }

    #[tokio::test]
    async fn test_resolve_model_id_is_none_when_the_shared_model_is_unreadable() {
        let model_id = resolve_model_id(None, || async { Err(anyhow!("access denied")) }).await;

        assert_eq!(model_id, None);
    }

    #[test]
    fn test_extract_text_returns_first_text_block() {
        let output = message_output(vec![ContentBlock::Text("a summary".to_string())]);

        assert_eq!(extract_text(Some(&output)).unwrap(), "a summary");
    }

    #[test]
    fn test_extract_text_preserves_whitespace() {
        // Callers do their own trimming and cleanup, so the raw text has to
        // survive this far intact.
        let output = message_output(vec![ContentBlock::Text("  padded  ".to_string())]);

        assert_eq!(extract_text(Some(&output)).unwrap(), "  padded  ");
    }

    #[test]
    fn test_extract_text_rejects_missing_output() {
        assert!(extract_text(None).is_err());
    }

    #[test]
    fn test_extract_text_skips_leading_reasoning_block() {
        // Thinking models put their (possibly omitted) reasoning ahead of the reply.
        let reasoning = ReasoningContentBlock::ReasoningText(
            ReasoningTextBlock::builder()
                .text("")
                .build()
                .expect("reasoning builds"),
        );
        let output = message_output(vec![
            ContentBlock::ReasoningContent(reasoning),
            ContentBlock::Text("a summary".to_string()),
        ]);

        assert_eq!(extract_text(Some(&output)).unwrap(), "a summary");
    }

    #[test]
    fn test_extract_text_rejects_response_without_text_block() {
        // A well-formed response with no text block, so there's no reply to
        // hand back. (A content-free Message isn't representable — the SDK
        // builder rejects it.)
        let output = message_output(vec![ContentBlock::CachePoint(
            CachePointBlock::builder()
                .r#type(CachePointType::Default)
                .build()
                .expect("cache point builds"),
        )]);

        assert!(extract_text(Some(&output)).is_err());
    }

    #[tokio::test]
    async fn test_is_credentialed_is_false_without_a_provider() {
        let config = SdkConfig::builder().build();

        assert!(!is_credentialed(&config).await);
    }

    #[tokio::test]
    async fn test_is_credentialed_is_true_with_resolvable_credentials() {
        let config = SdkConfig::builder()
            .credentials_provider(SharedCredentialsProvider::new(Credentials::for_tests()))
            .build();

        assert!(is_credentialed(&config).await);
    }

    /// Stands in for the real credential chain on a machine with no AWS setup:
    /// a provider is present, but resolving it fails. This is the realistic
    /// case — `aws_config::defaults` always installs a chain, so the
    /// no-provider-at-all branch barely occurs in production.
    #[derive(Debug)]
    struct UnresolvableProvider;

    impl ProvideCredentials for UnresolvableProvider {
        fn provide_credentials<'a>(&'a self) -> provider::future::ProvideCredentials<'a>
        where
            Self: 'a,
        {
            provider::future::ProvideCredentials::ready(Err(CredentialsError::not_loaded(
                "no credentials in this environment",
            )))
        }
    }

    #[tokio::test]
    async fn test_is_credentialed_is_false_when_the_provider_fails() {
        let config = SdkConfig::builder()
            .credentials_provider(SharedCredentialsProvider::new(UnresolvableProvider))
            .build();

        assert!(!is_credentialed(&config).await);
    }

    #[tokio::test]
    async fn test_with_timeout_passes_through_fast_results() {
        let result = with_timeout(Duration::from_secs(30), async { Ok("done") })
            .await
            .unwrap();

        assert_eq!(result, "done");
    }

    #[tokio::test]
    async fn test_with_timeout_reports_the_budget_it_exceeded() {
        let result: Result<()> = with_timeout(Duration::from_millis(10), async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(())
        })
        .await;

        let message = format!("{}", result.expect_err("should time out"));
        assert!(message.contains("10ms"), "{message}");
    }
}
