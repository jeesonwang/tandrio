#[path = "support/aux_fixture.rs"]
mod aux_fixture;
#[path = "support/temp_session.rs"]
mod temp_session;

#[path = "integration/agents_md_discovery.rs"]
mod agents_md_discovery;
#[path = "integration/auto_approval_e2e.rs"]
mod auto_approval_e2e;
#[path = "integration/auto_mode_transition.rs"]
mod auto_mode_transition;
#[path = "integration/aux_model.rs"]
mod aux_model;
#[path = "integration/backend_wiring.rs"]
mod backend_wiring;
#[path = "integration/background_tasks.rs"]
mod background_tasks;
#[path = "integration/cancel.rs"]
mod cancel;
#[path = "integration/config_commit.rs"]
mod config_commit;
#[path = "integration/extension_ops.rs"]
mod extension_ops;
#[path = "integration/extensions_e2e.rs"]
mod extensions_e2e;
#[path = "integration/handle_receipt_timeout.rs"]
mod handle_receipt_timeout;
#[path = "integration/image_prompt.rs"]
mod image_prompt;
#[path = "integration/image_tool_result.rs"]
mod image_tool_result;
#[path = "integration/mcp_lifecycle.rs"]
mod mcp_lifecycle;
#[path = "integration/mcp_policy.rs"]
mod mcp_policy;
#[path = "integration/model_switch_recovery.rs"]
mod model_switch_recovery;
#[path = "integration/multiagent_acceptance.rs"]
mod multiagent_acceptance;
#[path = "integration/native_history_snapshots.rs"]
mod native_history_snapshots;
#[path = "integration/parity_matrix.rs"]
mod parity_matrix;
#[path = "integration/policy.rs"]
mod policy;
#[path = "integration/prompt_acceptance.rs"]
mod prompt_acceptance;
#[path = "integration/read_before_edit.rs"]
mod read_before_edit;
#[path = "integration/reliable_events.rs"]
mod reliable_events;
#[path = "integration/reload_resources.rs"]
mod reload_resources;
#[path = "integration/rewind.rs"]
mod rewind;
#[path = "integration/session_tui_events.rs"]
mod session_tui_events;
#[path = "integration/skills_history.rs"]
mod skills_history;
#[path = "integration/subagents.rs"]
mod subagents;
#[path = "integration/subscribe.rs"]
mod subscribe;
#[path = "integration/todo_write.rs"]
mod todo_write;
#[path = "integration/tool_lifecycle.rs"]
mod tool_lifecycle;
#[path = "integration/tool_search_e2e.rs"]
mod tool_search_e2e;
#[path = "integration/turn_loop.rs"]
mod turn_loop;
