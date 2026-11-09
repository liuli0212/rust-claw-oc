use async_trait::async_trait;
use std::sync::Arc;

use crate::tools::protocol::ToolExecutionEnvelope;
use crate::tools::Tool;
use crate::tools::ToolContext;

const EXECUTION_NOTICES_PRIORITY: f32 = 850.0;
const EXECUTION_NOTICES_LAYER: u8 = 2;
const SKILL_CONTRACT_PRIORITY: f32 = 650.0;
const SKILL_CONTRACT_LAYER: u8 = 3;
const SKILL_INSTRUCTIONS_PRIORITY: f32 = 625.0;
const SKILL_INSTRUCTIONS_LAYER: u8 = 4;
const SKILL_STATE_PRIORITY: f32 = 600.0;
const SKILL_STATE_LAYER: u8 = 5;

/// Lifecycle hooks that allow extensions (such as SkillRuntime) to intercept
/// and modify AgentLoop behaviour without the main loop knowing about
/// skill-specific internals.
#[async_trait]
pub trait ExecutionExtension: Send + Sync {
    /// Called at the very start of each turn, before prompt assembly.
    /// An extension may intercept or directly handle the turn entirely.
    async fn before_turn_start(&self, input: &str) -> ExtensionDecision;

    /// Called before the system prompt is finalised.
    /// Extensions may inject skill-level prompt sections into the draft.
    async fn before_prompt_build(&self, draft: PromptDraft) -> PromptDraft;

    /// Called before the tool list is sent to the model.
    /// Extensions may filter, reorder or augment the visible tool set.
    async fn before_tool_resolution(&self, tools: Vec<Arc<dyn Tool>>) -> Vec<Arc<dyn Tool>>;

    async fn enrich_tool_context(&self, ctx: ToolContext) -> ToolContext {
        ctx
    }

    /// Called after every successful tool execution.
    /// Extensions may update internal state based on the result.
    async fn after_tool_result(&self, result: &ToolExecutionEnvelope);

    /// Called before a final text response is committed.
    /// Extensions may deny completion if artifact contracts are unmet.
    async fn before_finish(&self) -> FinishDecision;

    /// Called after the final text response has been accepted by all extensions and the
    /// run is about to commit its finished state.
    async fn on_finish_committed(&self, _summary: &str) {}
}

// ---------------------------------------------------------------------------
// Decision / Data types returned by extension hooks
// ---------------------------------------------------------------------------

/// Generic prompt section contributed by an `ExecutionExtension`.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionPromptSection {
    pub id: String,
    pub kind: crate::context_assembler::CandidateKind,
    pub priority_score: f32,
    pub layer: u8,
    pub content: String,
}

/// Carries extension-contributed prompt sections that should be injected
/// into the system prompt during assembly.
#[derive(Debug, Default, Clone)]
pub struct PromptDraft {
    /// A compact, auto-generated contract describing the active skill's
    /// name, version, allowed tools, hard gates and current phase.
    pub skill_contract: Option<String>,
    /// The skill's full instruction body (may be truncated by the assembler).
    pub skill_instructions: Option<String>,
    /// A human-readable summary of the skill's current execution state.
    pub skill_state_summary: Option<String>,
    /// General execution notices surfaced by runtime-level extensions.
    pub execution_notices: Option<String>,
    /// Generic extension sections allowing new extensions to contribute
    /// arbitrary layered prompt candidates without modifying `AgentContext`.
    pub custom_sections: Vec<ExtensionPromptSection>,
}

impl PromptDraft {
    pub fn append_execution_notice(&mut self, notice: impl Into<String>) {
        let notice = notice.into();
        if notice.trim().is_empty() {
            return;
        }
        self.execution_notices = Some(match self.execution_notices.take() {
            Some(existing) if !existing.trim().is_empty() => format!("{existing}\n\n{notice}"),
            _ => notice,
        });
    }

    pub fn push_section(&mut self, section: ExtensionPromptSection) {
        if !section.content.trim().is_empty() {
            self.custom_sections.push(section);
        }
    }

    /// Converts all draft fields into a unified list of `ExtensionPromptSection`s
    /// so `AgentContext` and `ContextAssembler` remain decoupled from skill-specific fields.
    pub fn into_sections(self) -> Vec<ExtensionPromptSection> {
        let mut sections = Vec::new();
        if let Some(notices) = self.execution_notices {
            if !notices.trim().is_empty() {
                sections.push(ExtensionPromptSection {
                    id: "execution_notices".to_string(),
                    kind: crate::context_assembler::CandidateKind::ExecutionNotices,
                    priority_score: EXECUTION_NOTICES_PRIORITY,
                    layer: EXECUTION_NOTICES_LAYER,
                    content: format!("--- [EXECUTION NOTICES] ---\n{notices}"),
                });
            }
        }
        if let Some(contract) = self.skill_contract {
            if !contract.trim().is_empty() {
                sections.push(ExtensionPromptSection {
                    id: "skill_contract".to_string(),
                    kind: crate::context_assembler::CandidateKind::SkillContract,
                    priority_score: SKILL_CONTRACT_PRIORITY,
                    layer: SKILL_CONTRACT_LAYER,
                    content: format!("--- [ACTIVE SKILL CONTRACT] ---\n{contract}"),
                });
            }
        }
        if let Some(instructions) = self.skill_instructions {
            if !instructions.trim().is_empty() {
                sections.push(ExtensionPromptSection {
                    id: "skill_instructions".to_string(),
                    kind: crate::context_assembler::CandidateKind::SkillInstructions,
                    priority_score: SKILL_INSTRUCTIONS_PRIORITY,
                    layer: SKILL_INSTRUCTIONS_LAYER,
                    content: format!("--- [ACTIVE SKILL INSTRUCTIONS] ---\n{instructions}"),
                });
            }
        }
        if let Some(state_summary) = self.skill_state_summary {
            if !state_summary.trim().is_empty() {
                sections.push(ExtensionPromptSection {
                    id: "skill_state_summary".to_string(),
                    kind: crate::context_assembler::CandidateKind::SkillStateSummary,
                    priority_score: SKILL_STATE_PRIORITY,
                    layer: SKILL_STATE_LAYER,
                    content: format!("--- [ACTIVE SKILL STATE] ---\n{state_summary}"),
                });
            }
        }
        sections.extend(self.custom_sections);
        sections
    }
}

/// Returned by `before_turn_start`.
#[derive(Debug)]
pub enum ExtensionDecision {
    /// Let the turn proceed normally.
    Continue,
    /// The extension wants to intercept this turn.
    Intercept { prompt_overlay: Option<String> },
    /// The extension handled this input directly and the loop should yield.
    Halt { message: String },
}

/// Returned by `before_finish`.
#[derive(Debug)]
pub enum FinishDecision {
    /// Completion is allowed.
    Allow,
    /// Completion is denied; the agent should continue working.
    Deny { reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_assembler::CandidateKind;

    #[test]
    fn prompt_draft_combines_execution_notices_and_preserves_sections() {
        let mut draft = PromptDraft::default();
        draft.append_execution_notice("first");
        draft.append_execution_notice("second");
        draft.push_section(ExtensionPromptSection {
            id: "custom".to_string(),
            kind: CandidateKind::ExecutionNotices,
            priority_score: 42.0,
            layer: 6,
            content: "custom content".to_string(),
        });
        draft.push_section(ExtensionPromptSection {
            id: "empty".to_string(),
            kind: CandidateKind::ExecutionNotices,
            priority_score: 1.0,
            layer: 6,
            content: "  ".to_string(),
        });

        let sections = draft.into_sections();
        assert_eq!(sections.len(), 2);
        assert!(sections[0].content.contains("first\n\nsecond"));
        assert_eq!(sections[1].id, "custom");
        assert_eq!(sections[1].priority_score, 42.0);
    }

    #[test]
    fn prompt_draft_ignores_empty_execution_notice() {
        let mut draft = PromptDraft::default();
        draft.append_execution_notice(" \n ");
        assert!(draft.into_sections().is_empty());
    }
}
