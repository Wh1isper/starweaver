//! Model request assembly helpers.

use std::collections::BTreeSet;

use chrono::Utc;
use starweaver_context::{AgentContext, AgentEvent, ModelCapability, ToolAvailabilityPolicy};
use starweaver_core::{ConversationId, RunId};
use starweaver_model::{
    CodexSettings, ContentPart, GatewaySettings, INSTRUCTION_DYNAMIC_METADATA,
    INSTRUCTION_ORIGIN_AGENT, INSTRUCTION_ORIGIN_DYNAMIC_INSTRUCTION, INSTRUCTION_ORIGIN_METADATA,
    INSTRUCTION_ORIGIN_TOOLSET, ModelMessage, ModelRequest, ModelRequestParameters,
    ModelRequestPart, ModelSettings, OpenAiResponsesSettings, PreparedInstruction, ProtocolFamily,
    ProviderSettings, ToolDefinition, attach_prepared_instructions, canonical_codex_routing_id,
    settings::SESSION_BOUND_PROMPT_CACHE_METADATA_KEY,
};
use starweaver_tools::{ToolKind, ToolRegistry, set_tool_metadata_kind};

use crate::{
    agent::{
        Agent, AgentError,
        runtime_helpers::{
            history_sanitize::sanitize_incomplete_tool_call_history,
            request_parts::request_instruction_insert_index, steering::is_steering_guard_prompt,
            tool_media::tool_return_media_prompt,
        },
    },
    output::OutputSchema,
    run::AgentRunState,
    trace::{SpanSpec, SpanStatus},
};

const HISTORY_COMPACTION_TRACE_RECORDED_METADATA: &str =
    "starweaver.history.compaction.trace_recorded";
const MAX_CODEACT_CATALOG_BYTES: usize = 32 * 1024;

struct OpenAiSessionBinding {
    provider_session_id: String,
    x_session_id: Option<String>,
}

#[derive(Clone, Copy)]
pub(in crate::agent) enum RequestPromptKind {
    Initial,
    Correction,
    Continuation,
}

impl Agent {
    fn attach_static_instruction_parts(&self, request: &mut ModelRequest) {
        if self.instructions.is_empty() {
            return;
        }
        let parts = self
            .instructions
            .iter()
            .map(|instruction| static_agent_instruction_part(instruction))
            .collect::<Vec<_>>();
        let insert_at = request_instruction_insert_index(request);
        request.parts.splice(insert_at..insert_at, parts);
    }

    pub(in crate::agent) fn prepare_request(
        &self,
        state: &AgentRunState,
        prompt: &str,
        initial_content: &[ContentPart],
        prompt_kind: RequestPromptKind,
        run_id: &RunId,
        conversation_id: &ConversationId,
    ) -> ModelRequest {
        let mut parts = Vec::new();
        if !state.pending_tool_returns.is_empty() {
            for tool_return in &state.pending_tool_returns {
                parts.push(ModelRequestPart::ToolReturn(tool_return.clone()));
                if let Some(media_prompt) = tool_return_media_prompt(tool_return) {
                    parts.push(media_prompt);
                }
            }
        } else if matches!(prompt_kind, RequestPromptKind::Initial) {
            parts.push(ModelRequestPart::UserPrompt {
                content: if initial_content.is_empty() {
                    vec![ContentPart::text(prompt)]
                } else {
                    initial_content.to_vec()
                },
                name: None,
                metadata: serde_json::Map::new(),
            });
        } else {
            let mut metadata = serde_json::Map::new();
            let is_steering_guard = is_steering_guard_prompt(prompt);
            if matches!(prompt_kind, RequestPromptKind::Continuation) || is_steering_guard {
                metadata.insert(
                    "starweaver.kind".to_string(),
                    serde_json::json!(if is_steering_guard {
                        "steering_guard"
                    } else {
                        "model_continuation"
                    }),
                );
                metadata.insert(
                    INSTRUCTION_DYNAMIC_METADATA.to_string(),
                    serde_json::json!(true),
                );
                metadata.insert(
                    INSTRUCTION_ORIGIN_METADATA.to_string(),
                    serde_json::json!(INSTRUCTION_ORIGIN_DYNAMIC_INSTRUCTION),
                );
                parts.push(ModelRequestPart::Instruction {
                    text: prompt.to_string(),
                    metadata,
                });
            } else {
                parts.push(ModelRequestPart::RetryPrompt {
                    text: prompt.to_string(),
                    tool_call_id: None,
                    metadata,
                });
            }
        }
        let mut request = ModelRequest {
            parts,
            timestamp: Some(Utc::now()),
            instructions: None,
            run_id: Some(run_id.clone()),
            conversation_id: Some(conversation_id.clone()),
            metadata: serde_json::Map::new(),
        };
        self.attach_static_instruction_parts(&mut request);
        request
    }

    pub(in crate::agent) async fn dynamic_instructions(
        &self,
        state: &AgentRunState,
    ) -> Result<Vec<String>, AgentError> {
        let mut instructions = Vec::new();
        for instruction in &self.dynamic_instructions {
            instructions.push(
                instruction
                    .instruction(state)
                    .await
                    .map_err(Self::dynamic_instruction_error)?,
            );
        }
        Ok(instructions)
    }

    pub(in crate::agent) fn inject_missing_static_instructions(
        &self,
        run_id: &RunId,
        conversation_id: &ConversationId,
        messages: &mut Vec<ModelMessage>,
    ) {
        if self.instructions.is_empty() {
            return;
        }
        let latest_request = messages.iter_mut().rev().find_map(|message| match message {
            ModelMessage::Request(request) => Some(request),
            ModelMessage::Response(_) => None,
        });
        let Some(request) = latest_request else {
            messages.push(ModelMessage::Request(ModelRequest {
                parts: self
                    .instructions
                    .iter()
                    .map(|instruction| static_agent_instruction_part(instruction))
                    .collect(),
                timestamp: Some(Utc::now()),
                instructions: None,
                run_id: Some(run_id.clone()),
                conversation_id: Some(conversation_id.clone()),
                metadata: serde_json::Map::new(),
            }));
            return;
        };
        let missing = self
            .instructions
            .iter()
            .filter(|instruction| !request_contains_instruction(request, instruction))
            .map(|instruction| static_agent_instruction_part(instruction))
            .collect::<Vec<_>>();
        if missing.is_empty() {
            return;
        }
        let insert_at = request_instruction_insert_index(request);
        request.parts.splice(insert_at..insert_at, missing);
    }

    pub(in crate::agent) async fn dynamic_instruction_parts(
        &self,
        state: &AgentRunState,
    ) -> Result<Vec<ModelRequestPart>, AgentError> {
        Ok(self
            .dynamic_instructions(state)
            .await?
            .into_iter()
            .map(|instruction| {
                let mut metadata = serde_json::Map::new();
                metadata.insert(
                    INSTRUCTION_DYNAMIC_METADATA.to_string(),
                    serde_json::json!(true),
                );
                metadata.insert(
                    INSTRUCTION_ORIGIN_METADATA.to_string(),
                    serde_json::json!(INSTRUCTION_ORIGIN_DYNAMIC_INSTRUCTION),
                );
                ModelRequestPart::Instruction {
                    text: instruction,
                    metadata,
                }
            })
            .collect())
    }

    pub(in crate::agent) fn effective_settings(
        &self,
        context: &AgentContext,
    ) -> Option<ModelSettings> {
        let mut settings = merge_settings_layers([
            self.session_affinity_settings(context),
            self.model.default_settings().cloned(),
            self.model_settings.clone(),
        ]);
        if let Some(settings) = settings.as_mut() {
            self.normalize_session_bound_settings(context, settings);
        }
        settings
    }

    fn openai_session_binding(&self, context: &AgentContext) -> Option<OpenAiSessionBinding> {
        if !matches!(
            self.model.profile().protocol,
            ProtocolFamily::OpenAiResponses
        ) {
            return None;
        }
        let affinity_id = context.session_id()?.as_str();
        if self.model.provider_name() == Some("codex") {
            return Some(OpenAiSessionBinding {
                provider_session_id: canonical_codex_routing_id(affinity_id),
                x_session_id: None,
            });
        }
        if self
            .model
            .profile()
            .supports_openai_responses_session_header
            || gateway_affinity_enabled(context)
        {
            return Some(OpenAiSessionBinding {
                provider_session_id: affinity_id.to_string(),
                x_session_id: Some(affinity_id.to_string()),
            });
        }
        None
    }

    fn normalize_session_bound_settings(
        &self,
        context: &AgentContext,
        settings: &mut ModelSettings,
    ) {
        let Some(binding) = self.openai_session_binding(context) else {
            return;
        };
        if let Some(x_session_id) = binding.x_session_id.as_ref() {
            settings
                .provider_settings
                .gateway
                .get_or_insert_with(GatewaySettings::default)
                .x_session_id = Some(x_session_id.clone());
            settings
                .extra_headers
                .retain(|name, _| !name.eq_ignore_ascii_case("x-session-id"));
            settings
                .extra_headers
                .insert("x-session-id".to_string(), x_session_id.clone());
        }
        if context
            .model_config
            .has_capability(&ModelCapability::OpenAiPromptCacheKey)
        {
            if self.model.provider_name() == Some("codex") {
                let codex = settings
                    .provider_settings
                    .codex
                    .get_or_insert_with(CodexSettings::default);
                codex.session_id = Some(binding.provider_session_id.clone());
                codex.thread_id = context
                    .run_id
                    .as_ref()
                    .map(|run_id| run_id.as_str().to_string());
            }
            settings.extra_body.remove("prompt_cache_key");
            settings
                .provider_settings
                .openai_responses
                .get_or_insert_with(OpenAiResponsesSettings::default)
                .prompt_cache_key = Some(binding.provider_session_id);
        }
    }

    fn normalize_session_bound_request_params(
        &self,
        context: &AgentContext,
        params: &mut ModelRequestParameters,
    ) {
        let Some(binding) = self.openai_session_binding(context) else {
            return;
        };
        if let Some(x_session_id) = binding.x_session_id {
            params
                .http
                .headers
                .retain(|name, _| !name.eq_ignore_ascii_case("x-session-id"));
            params
                .http
                .headers
                .insert("x-session-id".to_string(), x_session_id);
        }
        if context
            .model_config
            .has_capability(&ModelCapability::OpenAiPromptCacheKey)
        {
            params.http.extra_body.remove("prompt_cache_key");
            params.extra_body.insert(
                "prompt_cache_key".to_string(),
                serde_json::json!(binding.provider_session_id),
            );
            params.metadata.insert(
                SESSION_BOUND_PROMPT_CACHE_METADATA_KEY.to_string(),
                serde_json::json!(true),
            );
        }
    }

    fn session_affinity_settings(&self, context: &AgentContext) -> Option<ModelSettings> {
        let affinity_id = context.session_id()?.as_str();
        let provider_name = self.model.provider_name();
        let mut provider_settings = ProviderSettings::default();
        match self.model.profile().protocol {
            ProtocolFamily::OpenAiResponses if provider_name == Some("codex") => {
                let provider_session_id = canonical_codex_routing_id(affinity_id);
                provider_settings.codex = Some(CodexSettings {
                    session_id: Some(provider_session_id.clone()),
                    thread_id: context
                        .run_id
                        .as_ref()
                        .map(|run_id| run_id.as_str().to_string()),
                });
                if context
                    .model_config
                    .has_capability(&ModelCapability::OpenAiPromptCacheKey)
                {
                    provider_settings.openai_responses = Some(OpenAiResponsesSettings {
                        prompt_cache_key: Some(provider_session_id),
                        ..OpenAiResponsesSettings::default()
                    });
                }
            }
            ProtocolFamily::OpenAiResponses => {
                if let Some(binding) = self.openai_session_binding(context) {
                    if context
                        .model_config
                        .has_capability(&ModelCapability::OpenAiPromptCacheKey)
                    {
                        provider_settings.openai_responses = Some(OpenAiResponsesSettings {
                            prompt_cache_key: Some(binding.provider_session_id),
                            ..OpenAiResponsesSettings::default()
                        });
                    }
                    if let Some(x_session_id) = binding.x_session_id {
                        provider_settings.gateway = Some(GatewaySettings {
                            x_session_id: Some(x_session_id),
                            ..GatewaySettings::default()
                        });
                    }
                }
            }
            ProtocolFamily::GeminiGenerateContent | ProtocolFamily::BedrockConverse
                if gateway_affinity_enabled(context) =>
            {
                provider_settings.gateway = Some(GatewaySettings {
                    x_session_id: Some(affinity_id.to_string()),
                    ..GatewaySettings::default()
                });
            }
            ProtocolFamily::OpenAiChatCompletions
            | ProtocolFamily::AnthropicMessages
            | ProtocolFamily::GeminiGenerateContent
            | ProtocolFamily::BedrockConverse => {}
        }
        if provider_settings.is_empty() {
            None
        } else {
            Some(ModelSettings {
                provider_settings,
                ..ModelSettings::default()
            })
        }
    }

    pub(in crate::agent) async fn prepare_model_messages(
        &self,
        state: &mut AgentRunState,
        context: &mut AgentContext,
    ) -> Result<Vec<ModelMessage>, AgentError> {
        let mut messages = state.message_history.clone();
        for capability in &self.ordered_capabilities()? {
            let before_count = messages.len();
            messages = capability
                .prepare_model_messages_with_context(state, context, messages)
                .await
                .map_err(Self::capability_error)?;
            let after_count = messages.len();
            let trace_recorded = context
                .metadata
                .remove(HISTORY_COMPACTION_TRACE_RECORDED_METADATA)
                .is_some();
            if before_count != after_count && !trace_recorded {
                let span = self.trace_recorder.start_span(
                    SpanSpec::new("starweaver.history.compaction")
                        .with_attribute(
                            "starweaver.capability.name",
                            serde_json::json!(capability.spec().id.as_str()),
                        )
                        .with_attribute(
                            "starweaver.history.messages.before",
                            serde_json::json!(before_count),
                        )
                        .with_attribute(
                            "starweaver.history.messages.after",
                            serde_json::json!(after_count),
                        ),
                    &context.trace_context,
                );
                self.trace_recorder.close_span(&span, SpanStatus::Ok);
            }
        }
        let before_count = messages.len();
        messages = sanitize_incomplete_tool_call_history(messages);
        let after_count = messages.len();
        if before_count != after_count {
            let span = self.trace_recorder.start_span(
                SpanSpec::new("starweaver.history.sanitize_incomplete_tool_calls")
                    .with_attribute(
                        "starweaver.history.messages.before",
                        serde_json::json!(before_count),
                    )
                    .with_attribute(
                        "starweaver.history.messages.after",
                        serde_json::json!(after_count),
                    ),
                &context.trace_context,
            );
            self.trace_recorder.close_span(&span, SpanStatus::Ok);
        }
        Ok(messages)
    }

    pub(in crate::agent) async fn prepare_provider_messages(
        &self,
        state: &mut AgentRunState,
        context: &mut AgentContext,
        mut messages: Vec<ModelMessage>,
    ) -> Result<Vec<ModelMessage>, AgentError> {
        for capability in &self.ordered_capabilities()? {
            messages = capability
                .prepare_provider_messages_with_context(state, context, messages)
                .await
                .map_err(Self::capability_error)?;
        }
        Ok(messages)
    }

    pub(in crate::agent) fn codeact_denied_names(tools: &ToolRegistry) -> BTreeSet<String> {
        let mut denied = [
            "run_code",
            "run_recipe",
            "ask_user_question",
            "summarize",
            "delegate",
            "spawn_delegate",
            "wait_subagent",
            "steer_subagent",
            "cancel_subagent",
            "mcp_call_tool",
            "list_sessions",
            "get_session",
            "list_session_runs",
            "get_session_run",
            "replay_session_run",
            "create_session",
            "update_session",
            "delete_session",
            "start_session_run",
            "steer_session_run",
            "interrupt_session_run",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<BTreeSet<_>>();
        denied.extend(
            tools
                .names()
                .into_iter()
                .filter(|name| tools.requires_nested_invoker(name)),
        );
        denied
    }

    fn codeact_catalog_instruction(context: &mut AgentContext) -> Option<PreparedInstruction> {
        if !context.runtime.prepared_tool_names.contains("run_code") {
            return None;
        }
        let definitions = context
            .runtime
            .prepared_codeact_target_names
            .iter()
            .filter_map(|name| context.runtime.prepared_tool_definitions.get(name))
            .collect::<Vec<_>>();
        let catalog = definitions
            .iter()
            .map(|definition| {
                serde_json::json!({
                    "name": definition.name,
                    "description": definition.description,
                    "parameters": definition.parameters,
                    "return_schema": definition.return_schema,
                })
            })
            .collect::<Vec<_>>();
        let rendered = serde_json::to_string(&catalog).unwrap_or_else(|_| "[]".to_string());
        let bounded = if rendered.len() <= MAX_CODEACT_CATALOG_BYTES {
            rendered
        } else {
            // Return schemas can dominate otherwise-small catalogs (notably the
            // geometry-rich Computer Use family). Keep every exact target and
            // argument contract visible before failing closed, and mark the
            // bounded omission explicitly rather than silently exposing tools.
            let compact_catalog = definitions
                .iter()
                .map(|definition| {
                    serde_json::json!({
                        "name": definition.name,
                        "description": definition.description,
                        "parameters": definition.parameters,
                        "return_schema_omitted": true,
                    })
                })
                .collect::<Vec<_>>();
            let compact =
                serde_json::to_string(&compact_catalog).unwrap_or_else(|_| "[]".to_string());
            if compact.len() <= MAX_CODEACT_CATALOG_BYTES {
                context.publish_event(AgentEvent::new(
                    "codeact_catalog_return_schemas_omitted",
                    serde_json::json!({
                        "max_bytes": MAX_CODEACT_CATALOG_BYTES,
                        "targets": definitions.len(),
                    }),
                ));
                compact
            } else {
                let omitted_targets = context.runtime.prepared_codeact_target_names.len();
                context.runtime.prepared_codeact_target_names.clear();
                context.publish_event(AgentEvent::new(
                    "codeact_catalog_exceeded_limit",
                    serde_json::json!({
                        "max_bytes": MAX_CODEACT_CATALOG_BYTES,
                        "omitted_targets": omitted_targets,
                    }),
                ));
                "[]".to_string()
            }
        };
        let mut metadata = serde_json::Map::new();
        metadata.insert(
            INSTRUCTION_ORIGIN_METADATA.to_string(),
            serde_json::json!(INSTRUCTION_ORIGIN_TOOLSET),
        );
        metadata.insert(
            "starweaver_toolset_group".to_string(),
            serde_json::json!("codeact_catalog"),
        );
        Some(PreparedInstruction {
            text: format!(
                "<codeact_catalog>Use only these exact canonical targets from synchronous tools.call(name, arguments): {bounded}</codeact_catalog>"
            ),
            dynamic: true,
            metadata,
        })
    }

    fn freeze_prepared_tool_snapshot(
        context: &mut AgentContext,
        tools: &ToolRegistry,
        definitions: &[ToolDefinition],
    ) {
        context.runtime.prepared_tool_definitions = definitions
            .iter()
            .filter(|definition| tools.contains(&definition.name))
            .cloned()
            .map(|definition| (definition.name.clone(), definition))
            .collect();
        context.runtime.prepared_tool_names = context
            .runtime
            .prepared_tool_definitions
            .keys()
            .cloned()
            .collect();
        context.runtime.prepared_codeact_target_names = tools
            .codeact_definitions_for_context(context, &Self::codeact_denied_names(tools))
            .into_iter()
            .map(|definition| definition.name)
            .filter(|name| context.runtime.prepared_tool_names.contains(name))
            .collect();
    }

    pub(in crate::agent) async fn effective_request_params(
        &self,
        state: &AgentRunState,
        context: &mut AgentContext,
        tools: &ToolRegistry,
    ) -> Result<ModelRequestParameters, AgentError> {
        let mut params = self.request_params.clone();
        if params.output_schema.is_none() {
            params.output_schema = self
                .output_schema
                .as_ref()
                .map(OutputSchema::request_schema);
        }
        let mut names = params
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<BTreeSet<_>>();
        let mut output_names = BTreeSet::new();
        for function in &self.output_functions {
            let name = function.definition().name;
            if !output_names.insert(name.clone()) {
                return Err(AgentError::Capability(format!(
                    "duplicate output function name {name:?}"
                )));
            }
        }
        for tool in &mut params.tools {
            if output_names.contains(&tool.name) {
                return Err(AgentError::Capability(format!(
                    "output function name {:?} collides with request tool",
                    tool.name
                )));
            }
            set_tool_metadata_kind(&mut tool.metadata, ToolKind::Function);
        }
        for function in &self.output_functions {
            let mut tool = function.definition().tool_definition();
            set_tool_metadata_kind(&mut tool.metadata, ToolKind::Output);
            if names.insert(tool.name.clone()) {
                params.tools.push(tool);
            }
        }
        let (tool_definitions, availability_report) =
            tools.definitions_and_availability_for_context(context);
        if !availability_report.unavailable.is_empty() {
            let unavailable = availability_report.unavailable.clone();
            context.publish_event(AgentEvent::new(
                "tools_unavailable",
                serde_json::json!({
                    "available": availability_report.available,
                    "unavailable": availability_report.unavailable,
                }),
            ));
            if context.tool_config.unavailable_tool_policy == ToolAvailabilityPolicy::FailRun {
                return Err(AgentError::Capability(format!(
                    "unavailable tools rejected by policy: {}",
                    unavailable.join(", ")
                )));
            }
        }
        for mut tool in tool_definitions {
            if output_names.contains(&tool.name) {
                return Err(AgentError::Capability(format!(
                    "output function name {:?} collides with runtime tool",
                    tool.name
                )));
            }
            set_tool_metadata_kind(&mut tool.metadata, ToolKind::Function);
            if names.insert(tool.name.clone()) {
                params.tools.push(tool);
            }
        }
        params.tools = self.prepare_tools(state, context, params.tools).await?;
        Self::freeze_prepared_tool_snapshot(context, tools, &params.tools);
        if let Some(instruction) = Self::codeact_catalog_instruction(context) {
            params.instructions.push(instruction);
        }
        for instruction in tools.instructions() {
            let mut metadata = serde_json::Map::new();
            metadata.insert(
                INSTRUCTION_ORIGIN_METADATA.to_string(),
                serde_json::json!(INSTRUCTION_ORIGIN_TOOLSET),
            );
            metadata.insert(
                INSTRUCTION_DYNAMIC_METADATA.to_string(),
                serde_json::json!(instruction.dynamic),
            );
            metadata.insert(
                "starweaver_toolset_group".to_string(),
                serde_json::json!(instruction.group.clone()),
            );
            params.instructions.push(PreparedInstruction {
                text: instruction.render_xml(),
                dynamic: instruction.dynamic,
                metadata,
            });
        }
        self.normalize_session_bound_request_params(context, &mut params);
        Ok(params)
    }

    pub(in crate::agent) fn attach_prepared_request_instructions(
        messages: Vec<ModelMessage>,
        params: &ModelRequestParameters,
    ) -> Vec<ModelMessage> {
        attach_prepared_instructions(messages, &params.instructions)
    }

    pub(in crate::agent) fn fill_message_metadata(
        message: &mut ModelMessage,
        run_id: &RunId,
        conversation_id: &ConversationId,
    ) {
        match message {
            ModelMessage::Request(request) => {
                request.run_id.get_or_insert_with(|| run_id.clone());
                request
                    .conversation_id
                    .get_or_insert_with(|| conversation_id.clone());
                request.timestamp.get_or_insert_with(Utc::now);
            }
            ModelMessage::Response(response) => {
                response.run_id.get_or_insert_with(|| run_id.clone());
                response
                    .conversation_id
                    .get_or_insert_with(|| conversation_id.clone());
                response.timestamp.get_or_insert_with(Utc::now);
            }
        }
    }

    pub(in crate::agent) fn validate_model_request_messages(
        messages: &[ModelMessage],
    ) -> Result<(), AgentError> {
        if messages.is_empty() {
            return Err(AgentError::Capability(
                "prepared model history cannot be empty".to_string(),
            ));
        }
        if !matches!(messages.last(), Some(ModelMessage::Request(_))) {
            return Err(AgentError::Capability(
                "prepared model history must end with a model request".to_string(),
            ));
        }
        Ok(())
    }
}

fn merge_settings_layers(
    layers: impl IntoIterator<Item = Option<ModelSettings>>,
) -> Option<ModelSettings> {
    let mut merged = None::<ModelSettings>;
    for layer in layers.into_iter().flatten() {
        merged = Some(match merged {
            Some(current) => current.merge(&layer),
            None => layer,
        });
    }
    merged
}

fn gateway_affinity_enabled(context: &AgentContext) -> bool {
    context
        .metadata
        .get("starweaver.gateway_session_affinity")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

fn static_agent_instruction_part(instruction: &str) -> ModelRequestPart {
    let mut metadata = serde_json::Map::new();
    metadata.insert(
        INSTRUCTION_DYNAMIC_METADATA.to_string(),
        serde_json::json!(false),
    );
    metadata.insert(
        INSTRUCTION_ORIGIN_METADATA.to_string(),
        serde_json::json!(INSTRUCTION_ORIGIN_AGENT),
    );
    ModelRequestPart::Instruction {
        text: instruction.to_string(),
        metadata,
    }
}

fn request_contains_instruction(request: &ModelRequest, text: &str) -> bool {
    request.instructions.as_deref() == Some(text)
        || request.parts.iter().any(|part| match part {
            ModelRequestPart::SystemPrompt { text: existing, .. }
            | ModelRequestPart::Instruction { text: existing, .. } => existing == text,
            _ => false,
        })
}
