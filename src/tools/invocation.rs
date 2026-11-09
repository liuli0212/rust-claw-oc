use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::Notify;

use crate::core::extensions::ExecutionExtension;
use crate::core::{ExecutionGuardSignal, ExecutionGuardState};
use crate::tools::{Tool, ToolContext};
use crate::trace::TraceContext;

pub(crate) const DEFAULT_TOOL_TIMEOUT_SEC: u64 = 120;
pub(crate) const DEFAULT_CODE_MODE_NESTED_TOOL_TIMEOUT_SEC: u64 = 85;
pub(crate) const MAX_REQUESTED_BASH_TIMEOUT_SEC: u64 = 30 * 60;

pub(crate) fn is_code_mode_nested_tool(tool_name: &str) -> bool {
    !matches!(
        tool_name,
        "exec"
            | "wait"
            | "ask_user_question"
            | "subagent"
            | "task_plan"
            | "manage_schedule"
            | "send_telegram_message"
    )
}

pub(crate) fn effective_tool_timeout(
    tool_name: &str,
    args: &Value,
    default_timeout: Duration,
    hard_cap: Duration,
) -> Duration {
    let default_timeout = default_timeout.min(hard_cap);
    if tool_name != "execute_bash" {
        return default_timeout;
    }

    args.get("timeout")
        .and_then(Value::as_u64)
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .map(|timeout| timeout.min(hard_cap))
        .unwrap_or(default_timeout)
}

#[derive(Debug)]
pub(crate) enum ToolCallOrigin {
    TopLevel,
    CodeModeNested,
}

impl ToolCallOrigin {
    fn hidden_tool_message(&self, tool_name: &str) -> String {
        match self {
            Self::CodeModeNested => {
                format!("Tool `{tool_name}` is not available inside code mode.")
            }
            Self::TopLevel => {
                format!("Tool `{tool_name}` is not visible in this execution context.")
            }
        }
    }

    fn exhausted_budget_message(&self) -> String {
        match self {
            Self::CodeModeNested => {
                "No remaining steps: nested tool call limit reached.".to_string()
            }
            Self::TopLevel => "No remaining steps: tool call limit reached.".to_string(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ToolExecutionOutcome {
    pub(crate) result: String,
    pub(crate) is_error: bool,
    pub(crate) stopped: bool,
    pub(crate) timed_out: bool,
    pub(crate) guard_signal: Option<ExecutionGuardSignal>,
}

impl ToolExecutionOutcome {
    fn error(result: String) -> Self {
        Self {
            result,
            is_error: true,
            stopped: false,
            timed_out: false,
            guard_signal: None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ToolExecutionRequest {
    pub(crate) call_id: Option<String>,
    pub(crate) tool_name: String,
    pub(crate) args: Value,
    pub(crate) origin: ToolCallOrigin,
    pub(crate) timeout: Duration,
    pub(crate) trace_ctx: Option<TraceContext>,
    pub(crate) context_parent_span_id: Option<String>,
}

#[derive(Clone)]
pub(crate) struct CodeModeExecutorContext {
    pub(crate) service: crate::code_mode::service::CodeModeService,
    pub(crate) trace_bus: Arc<crate::trace::TraceBus>,
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) output: Arc<dyn crate::core::AgentOutput>,
}

#[derive(Debug, Clone)]
pub(crate) struct StepBudgetHandle(Arc<AtomicUsize>);

impl StepBudgetHandle {
    pub(crate) fn new(remaining_steps: usize) -> Self {
        Self(Arc::new(AtomicUsize::new(remaining_steps)))
    }

    pub(crate) fn remaining_steps(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    fn try_consume(&self) -> bool {
        let mut current = self.0.load(Ordering::Relaxed);
        loop {
            if current == 0 {
                return false;
            }
            match self.0.compare_exchange_weak(
                current,
                current - 1,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(v) => current = v,
            }
        }
    }
}

pub(crate) struct UnifiedToolExecutorConfig {
    pub(crate) current_tools: Vec<Arc<dyn Tool>>,
    pub(crate) visible_tools: Vec<String>,
    pub(crate) extensions: Vec<Arc<dyn ExecutionExtension>>,
    pub(crate) session_id: String,
    pub(crate) reply_to: String,
    pub(crate) step_budget: StepBudgetHandle,
    pub(crate) session_deadline: Option<Instant>,
    pub(crate) cancel_token: Arc<Notify>,
    pub(crate) is_autopilot: bool,
    pub(crate) todos_path: PathBuf,
    pub(crate) execution_guard_state: Arc<Mutex<ExecutionGuardState>>,
    pub(crate) code_mode: Option<CodeModeExecutorContext>,
}

#[derive(Clone)]
pub(crate) struct UnifiedToolExecutor {
    // Shared policy boundary for top-level tool calls and code-mode nested calls.
    // Every successful path reaches Tool::execute through this type.
    current_tools: Vec<Arc<dyn Tool>>,
    visible_tools: Vec<String>,
    extensions: Vec<Arc<dyn ExecutionExtension>>,
    session_id: String,
    reply_to: String,
    step_budget: StepBudgetHandle,
    session_deadline: Option<Instant>,
    cancel_token: Arc<Notify>,
    is_autopilot: bool,
    todos_path: PathBuf,
    execution_guard_state: Arc<Mutex<ExecutionGuardState>>,
    code_mode: Option<CodeModeExecutorContext>,
}

impl UnifiedToolExecutor {
    pub(crate) fn new(config: UnifiedToolExecutorConfig) -> Self {
        Self {
            current_tools: config.current_tools,
            visible_tools: config.visible_tools,
            extensions: config.extensions,
            session_id: config.session_id,
            reply_to: config.reply_to,
            step_budget: config.step_budget,
            session_deadline: config.session_deadline,
            cancel_token: config.cancel_token,
            is_autopilot: config.is_autopilot,
            todos_path: config.todos_path,
            execution_guard_state: config.execution_guard_state,
            code_mode: config.code_mode,
        }
    }

    pub(crate) fn remaining_steps(&self) -> usize {
        self.step_budget.remaining_steps()
    }

    pub(crate) fn autopilot_denial_for_call(
        &self,
        call_name: &str,
        call_args: &Value,
    ) -> Option<String> {
        if !self.is_autopilot {
            return None;
        }

        let tool_has_effects = self
            .current_tools
            .iter()
            .find(|tool| tool.name() == call_name)
            .map(|tool| tool.has_side_effects())
            .unwrap_or(true);
        if !tool_has_effects {
            return None;
        }

        if self.todos_path.exists() {
            return None;
        }

        let is_creating_todos = match call_name {
            "write_file" => call_args
                .get("path")
                .and_then(|p| p.as_str())
                .and_then(|p| std::path::Path::new(p).file_name())
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("TODOS.md"))
                .unwrap_or(false),
            "execute_bash" => call_args
                .get("command")
                .and_then(|c| c.as_str())
                .map(|cmd| cmd.contains("TODOS.md"))
                .unwrap_or(false),
            _ => false,
        };
        if is_creating_todos {
            return None;
        }

        Some(
            "[System Error] Action Denied. Autopilot 模式下必须先创建并规划 TODOS.md。".to_string(),
        )
    }

    async fn prepare_tool_context(
        &self,
        trace_ctx: Option<&TraceContext>,
        parent_span_id: Option<String>,
    ) -> ToolContext {
        let mut ctx = ToolContext::new(self.session_id.clone(), self.reply_to.clone());
        ctx.visible_tools = self.visible_tools.clone();
        ctx.call_chain_budget.remaining_steps = Some(self.remaining_steps());
        ctx.call_chain_budget.remaining_timeout_sec = self.remaining_session_timeout_sec();
        if let Some(trace_ctx) = trace_ctx {
            ctx.trace = Some(crate::tools::protocol::ToolTraceContext {
                trace_id: trace_ctx.trace_id.clone(),
                run_id: trace_ctx.run_id.clone(),
                root_session_id: trace_ctx.root_session_id.clone(),
                task_id: trace_ctx.task_id.clone(),
                turn_id: trace_ctx.turn_id.clone(),
                iteration: trace_ctx.iteration,
                parent_span_id,
            });
        }
        for ext in &self.extensions {
            ctx = ext.enrich_tool_context(ctx).await;
        }
        ctx
    }

    pub(crate) async fn execute(&self, request: ToolExecutionRequest) -> ToolExecutionOutcome {
        let Some(tool) = self
            .current_tools
            .iter()
            .find(|tool| tool.name() == request.tool_name)
        else {
            return ToolExecutionOutcome::error(format!("Tool not found: {}", request.tool_name));
        };

        if !self.visible_tools.contains(&request.tool_name) {
            return ToolExecutionOutcome::error(
                request.origin.hidden_tool_message(&request.tool_name),
            );
        }

        if let Some(reason) = self.autopilot_denial_for_call(&request.tool_name, &request.args) {
            return ToolExecutionOutcome::error(reason);
        }

        if matches!(request.origin, ToolCallOrigin::TopLevel)
            && matches!(request.tool_name.as_str(), "exec" | "wait")
        {
            if let Some(code_mode) = &self.code_mode {
                let call = crate::context::FunctionCall {
                    name: request.tool_name.clone(),
                    args: request.args.clone(),
                    id: request.call_id.clone(),
                };
                let mut exec_outcome = crate::code_mode::entry::dispatch_tool_call(
                    &call,
                    crate::code_mode::entry::CodeModeDispatchConfig {
                        current_tools: self.current_tools.clone(),
                        extensions: self.extensions.clone(),
                        service: code_mode.service.clone(),
                        session_id: self.session_id.clone(),
                        reply_to: self.reply_to.clone(),
                        remaining_steps: self.remaining_steps(),
                        session_deadline: self.session_deadline,
                        iteration_trace_ctx: request.trace_ctx.clone(),
                        parent_span_id: request.context_parent_span_id.clone(),
                        trace_bus: code_mode.trace_bus.clone(),
                        provider: code_mode.provider.clone(),
                        model: code_mode.model.clone(),
                        cancel_token: self.cancel_token.clone(),
                        output: code_mode.output.clone(),
                        is_autopilot: self.is_autopilot,
                        todos_path: self.todos_path.clone(),
                        execution_guard_state: self.execution_guard_state.clone(),
                    },
                )
                .await;
                if let Some(signal) = self.record_action_outcome(
                    &request.tool_name,
                    &request.args,
                    exec_outcome.is_error,
                ) {
                    exec_outcome.result = signal.message().to_string();
                    exec_outcome.is_error = true;
                    exec_outcome.guard_signal = Some(signal);
                }
                return ToolExecutionOutcome {
                    result: exec_outcome.result,
                    is_error: exec_outcome.is_error,
                    stopped: exec_outcome.stopped,
                    timed_out: false,
                    guard_signal: exec_outcome.guard_signal,
                };
            }
        }

        if !self.step_budget.try_consume() {
            return ToolExecutionOutcome::error(request.origin.exhausted_budget_message());
        }

        let mut outcome = self.invoke_tool(tool.clone(), &request).await;
        if let Some(signal) =
            self.record_action_outcome(&request.tool_name, &request.args, outcome.is_error)
        {
            outcome.result = signal.message().to_string();
            outcome.is_error = true;
            outcome.guard_signal = Some(signal);
        }
        outcome
    }

    async fn invoke_tool(
        &self,
        tool: Arc<dyn Tool>,
        request: &ToolExecutionRequest,
    ) -> ToolExecutionOutcome {
        let ctx = self
            .prepare_tool_context(
                request.trace_ctx.as_ref(),
                request.context_parent_span_id.clone(),
            )
            .await;

        let (result, is_error, stopped, timed_out) = tokio::select! {
            exec_res = tokio::time::timeout(
                request.timeout,
                tool.execute(request.args.clone(), &ctx)
            ) => {
                match exec_res {
                    Ok(Ok(res)) => (res, false, false, false),
                    Ok(Err(err)) => (format!("Tool error: {}", err), true, false, false),
                    Err(err) => (format!("Timeout executing {}: {}", request.tool_name, err), true, false, true),
                }
            }
            _ = self.cancel_token.notified() => {
                ("Tool execution interrupted by user.".to_string(), true, true, false)
            }
        };

        ToolExecutionOutcome {
            result,
            is_error,
            stopped,
            timed_out,
            guard_signal: None,
        }
    }

    pub(crate) fn record_action_outcome(
        &self,
        call_name: &str,
        call_args: &Value,
        is_error: bool,
    ) -> Option<ExecutionGuardSignal> {
        if !self.is_autopilot {
            return None;
        }

        let mut guard_state = self
            .execution_guard_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard_state.record_action_outcome(call_name, call_args, is_error)
    }

    fn remaining_session_timeout_sec(&self) -> Option<u64> {
        self.session_deadline.map(|deadline| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            remaining.as_secs().max(1)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn effective_tool_timeout_honors_execute_bash_timeout_argument() {
        let timeout = effective_tool_timeout(
            "execute_bash",
            &json!({ "timeout": 600 }),
            Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SEC),
            Duration::from_secs(MAX_REQUESTED_BASH_TIMEOUT_SEC),
        );

        assert_eq!(timeout, Duration::from_secs(600));
    }

    #[test]
    fn effective_tool_timeout_caps_execute_bash_timeout_argument() {
        let timeout = effective_tool_timeout(
            "execute_bash",
            &json!({ "timeout": MAX_REQUESTED_BASH_TIMEOUT_SEC + 1 }),
            Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SEC),
            Duration::from_secs(MAX_REQUESTED_BASH_TIMEOUT_SEC),
        );

        assert_eq!(timeout, Duration::from_secs(MAX_REQUESTED_BASH_TIMEOUT_SEC));
    }

    #[test]
    fn effective_tool_timeout_ignores_timeout_for_non_bash_tools() {
        let timeout = effective_tool_timeout(
            "read_file",
            &json!({ "timeout": 600 }),
            Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SEC),
            Duration::from_secs(MAX_REQUESTED_BASH_TIMEOUT_SEC),
        );

        assert_eq!(timeout, Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SEC));
    }

    #[test]
    fn effective_tool_timeout_uses_default_for_zero_bash_timeout() {
        let timeout = effective_tool_timeout(
            "execute_bash",
            &json!({ "timeout": 0 }),
            Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SEC),
            Duration::from_secs(MAX_REQUESTED_BASH_TIMEOUT_SEC),
        );

        assert_eq!(timeout, Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SEC));
    }
}
