#![allow(missing_docs, clippy::unwrap_used)]

use std::sync::Arc;

use starweaver_agent::{
    AgentSpec, AgentSpecRegistry, FunctionModel, FunctionModelInfo, ModelCorrectionRetryPreset,
    ModelSettings, RetryPolicyPreset, TestModel, get_model_config, get_model_settings,
    model_runtime_preset,
};
use starweaver_context::AgentContext;
use starweaver_core::SessionId;
use starweaver_model::{ModelMessage, ModelProfile, ModelResponse, ProtocolFamily};
use starweaver_usage::Usage;

#[tokio::test]
async fn agent_spec_loads_yaml_and_builds_agent() {
    let spec = AgentSpec::from_yaml(
        r"
name: helper
instructions:
  - Be concise
model:
  model_id: test-model
preset:
  runtime:
    max_steps: 4
    output_retries: 1
  retry:
    model_correction_retries: 0
",
    )
    .unwrap();
    let registry = AgentSpecRegistry::new()
        .with_model("test-model", Arc::new(TestModel::with_text("from spec")));

    let agent = spec.builder(&registry).unwrap().build();
    assert_eq!(
        spec.preset.retry.as_ref().unwrap().model_correction_retries,
        ModelCorrectionRetryPreset::Limit(0)
    );
    let result = agent.run("hello").await.unwrap();

    assert_eq!(spec.name, "helper");
    assert_eq!(result.output, "from spec");
}

#[tokio::test]
async fn agent_spec_applies_run_wide_model_correction_budget() {
    let spec = AgentSpec::from_yaml(
        r"
name: strict-helper
model:
  model_id: test-model
preset:
  retry:
    output_retries: 1
    model_correction_retries: 0
output:
  schema:
    name: answer
    schema:
      type: object
      required: [answer]
    strict: true
",
    )
    .unwrap();
    let registry = AgentSpecRegistry::new()
        .with_model("test-model", Arc::new(TestModel::with_text("not json")));

    let error = spec
        .builder(&registry)
        .unwrap()
        .build()
        .run("hello")
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        starweaver_agent::AgentError::ModelCorrectionRetryLimitExceeded {
            retries: 0,
            max_retries: 0
        }
    ));
}

#[tokio::test]
async fn retry_preset_null_disables_named_model_correction_limit() {
    let spec = AgentSpec::from_yaml(
        r"
name: disabled-correction-limit
model:
  model_id: test-model
preset:
  retry_preset: bounded
  retry:
    model_correction_retries: null
output:
  retries: 1
  schema:
    name: answer
    schema:
      type: object
      required: [answer]
    strict: true
",
    )
    .unwrap();
    assert_eq!(
        spec.preset.retry.as_ref().unwrap().model_correction_retries,
        ModelCorrectionRetryPreset::Disabled
    );
    let registry = AgentSpecRegistry::new()
        .with_model(
            "test-model",
            Arc::new(TestModel::with_responses(vec![
                ModelResponse::text("not json"),
                ModelResponse::text(r#"{"answer":"ok"}"#),
            ])),
        )
        .with_retry_preset(
            "bounded",
            RetryPolicyPreset {
                model_correction_retries: ModelCorrectionRetryPreset::Limit(0),
                ..RetryPolicyPreset::default()
            },
        );

    let result = spec
        .builder(&registry)
        .unwrap()
        .build()
        .run("hello")
        .await
        .unwrap();

    assert_eq!(result.structured_output.unwrap()["answer"], "ok");
}

#[test]
fn retry_preset_omission_is_explicitly_inherited() {
    let inherited = RetryPolicyPreset::default();
    assert_eq!(
        inherited.model_correction_retries,
        ModelCorrectionRetryPreset::Inherit
    );
}

#[test]
fn model_presets_resolve_settings_configs_and_runtime_aliases() {
    let settings = get_model_settings("openai_responses_high_fast").unwrap();
    assert_eq!(settings.max_tokens, Some(32 * 1024));
    assert_eq!(settings.thinking.as_ref().unwrap().effort, "high");
    assert!(settings.service_tier.is_some());

    let config = get_model_config("claude").unwrap();
    assert_eq!(config.context_window, 1_000_000);
    assert!(config.profile.supports_document_input);

    let preset = model_runtime_preset(
        "gpt-main",
        "openai",
        "gpt-5.1",
        "openai_responses_high",
        "gpt5_270k",
    )
    .unwrap();
    assert_eq!(preset.model_id, "gpt-main");
    assert_eq!(
        preset.protocol,
        starweaver_agent::ProtocolFamily::OpenAiResponses
    );
    assert_eq!(preset.config.context_window, 270_000);
    assert!(preset.config.profile.supports_openai_prompt_cache_key);
}

#[tokio::test]
async fn agent_spec_resolves_built_in_model_settings_preset() {
    let spec = AgentSpec::from_yaml(
        r"
name: preset-helper
model:
  model_id: test-model
  settings_preset: anthropic_low
  settings:
    max_tokens: 99
",
    )
    .unwrap();
    let registry =
        AgentSpecRegistry::new().with_model("test-model", Arc::new(TestModel::with_text("preset")));

    let agent = spec.builder(&registry).unwrap().build();
    let result = agent.run("hello").await.unwrap();

    assert_eq!(result.output, "preset");
}

#[test]
fn agent_spec_infers_oauth_model_ids_like_starweaver_sdk() {
    let spec = AgentSpec::from_yaml(
        r"
name: oauth-helper
model:
  model_id: oauth@codex:gpt-5.5
",
    )
    .unwrap();
    let _agent = spec.builder(&AgentSpecRegistry::new()).unwrap().build();
}

#[test]
fn agent_spec_rejects_invalid_oauth_model_ids() {
    let spec = AgentSpec::from_yaml(
        r"
name: invalid-oauth-helper
model:
  model_id: oauth@codex
",
    )
    .unwrap();
    let Err(error) = spec.builder(&AgentSpecRegistry::new()) else {
        panic!("invalid oauth model id should fail");
    };

    assert!(matches!(
        error,
        starweaver_agent::AgentSpecError::InvalidOAuthModel { model_id }
            if model_id == "oauth@codex"
    ));
}

#[tokio::test]
async fn agent_spec_registered_model_takes_precedence_over_oauth_inference() {
    let spec = AgentSpec::from_yaml(
        r"
name: registered-oauth-helper
model:
  model_id: oauth@codex:gpt-5.5
",
    )
    .unwrap();
    let registry = AgentSpecRegistry::new().with_model(
        "oauth@codex:gpt-5.5",
        Arc::new(TestModel::with_text("registered")),
    );

    let result = spec
        .builder(&registry)
        .unwrap()
        .build()
        .run("hello")
        .await
        .unwrap();

    assert_eq!(result.output, "registered");
}

#[tokio::test]
async fn agent_spec_model_settings_preset_reaches_runtime_requests() {
    let spec = AgentSpec::from_yaml(
        r"
name: settings-helper
model:
  model_id: settings-model
  settings_preset: openai_responses_high
  settings:
    max_tokens: 99
",
    )
    .unwrap();
    let model = FunctionModel::new(
        |_messages: Vec<ModelMessage>,
         settings: Option<ModelSettings>,
         _info: FunctionModelInfo| {
            let Some(settings) = settings else {
                panic!("settings preset should reach model request");
            };
            assert_eq!(settings.max_tokens, Some(99));
            let Some(thinking) = settings.thinking.as_ref() else {
                panic!("thinking preset should reach model request");
            };
            assert_eq!(thinking.effort, "high");
            Ok(ModelResponse::text("settings ok"))
        },
    );
    let registry = AgentSpecRegistry::new().with_model("settings-model", Arc::new(model));

    let result = spec
        .builder(&registry)
        .unwrap()
        .build()
        .run("hello")
        .await
        .unwrap();

    assert_eq!(result.output, "settings ok");
}

#[tokio::test]
async fn agent_spec_preserves_transport_session_support_and_projects_cache_capability() {
    let spec = AgentSpec::from_yaml(
        r"
name: session-cache-helper
model:
  model_id: session-model
  config_preset: gpt5_270k
",
    )
    .unwrap();
    let mut profile = ModelProfile::for_protocol(ProtocolFamily::OpenAiResponses);
    profile.supports_openai_responses_session_header = true;
    let model = FunctionModel::new(
        |_messages: Vec<ModelMessage>,
         settings: Option<ModelSettings>,
         _info: FunctionModelInfo| {
            let cache_key = settings
                .as_ref()
                .and_then(|settings| settings.provider_settings.openai_responses.as_ref())
                .and_then(|settings| settings.prompt_cache_key.as_deref());
            assert_eq!(cache_key, Some("session-agent-spec"));
            Ok(ModelResponse::text("cache bound"))
        },
    )
    .with_profile(profile);
    let registry = AgentSpecRegistry::new().with_model("session-model", Arc::new(model));
    let agent = spec.builder(&registry).unwrap().build();
    let mut context = AgentContext::default();
    context.set_session_id(SessionId::from_string("session-agent-spec"));

    let result = agent.run_with_context("hello", &mut context).await.unwrap();

    assert_eq!(result.output, "cache bound");
}

#[tokio::test]
async fn agent_spec_context_window_does_not_default_to_accumulated_usage_limit() {
    let spec = AgentSpec::from_yaml(
        r"
name: context-window-helper
model:
  model_id: usage-model
  config_preset: gpt5_270k
",
    )
    .unwrap();
    let model = TestModel::with_responses(vec![ModelResponse {
        usage: Usage {
            requests: 1,
            input_tokens: 200_000,
            cache_write_tokens: 0,
            cache_write_1h_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 100_001,
            total_tokens: 300_001,
            tool_calls: 0,
        },
        ..ModelResponse::text("usage ok")
    }]);
    let registry = AgentSpecRegistry::new().with_model("usage-model", Arc::new(model));

    let result = spec
        .builder(&registry)
        .unwrap()
        .build()
        .run("hello")
        .await
        .unwrap();

    assert_eq!(result.output, "usage ok");
    assert_eq!(result.state.usage.total_tokens, 300_001);
}
