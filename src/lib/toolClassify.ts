const DSH_MCP_TOOLS = new Set([
  "dsh_explore",
  "dsh_research",
  "dsh_verify",
  "dsh_worker_status",
]);

/** 工具调用按前缀归类;未匹配的归"其他" */
export function classifyTool(toolName: string): string {
  const n = toolName.toLowerCase();
  // 覆盖双下划线 mcp__*（Claude/ZCode/Codex）、单下划线 mcp_*（Hermes）、历史 mcp_tool、
  // Antigravity Lazy MCP 原语（call_mcp_tool/list_resources/read_resource）以及 Eager 模式 dsh_* MCP 工具
  if (
    n.startsWith("mcp_") ||
    n === "call_mcp_tool" ||
    n === "list_resources" ||
    n === "read_resource" ||
    DSH_MCP_TOOLS.has(n)
  ) {
    return "MCP";
  }
  if (
    n === "bash" ||
    n === "shell" ||
    n.startsWith("terminal") ||
    n === "run_command" ||
    n === "command_status" ||
    n === "send_command_input" ||
    n === "read_terminal"
  ) {
    return "Shell";
  }
  if (
    [
      "read",
      "edit",
      "write",
      "glob",
      "grep",
      "notebookedit",
      "multiedit",
      "read_file",
      "write_file",
      "edit_file",
      "view_file",
      "write_to_file",
      "replace_file_content",
      "multi_replace_file_content",
      "grep_search",
      "find_by_name",
      "list_dir",
      "view_file_outline",
      "view_code_item",
      "view_content_chunk",
    ].includes(n)
  ) {
    return "文件";
  }
  if (n === "skill" || n === "skills" || n.startsWith("skill__")) return "Skill";
  if (
    n === "webfetch" ||
    n === "websearch" ||
    n.startsWith("web_") ||
    n === "search_web" ||
    n === "read_url_content"
  ) {
    return "Web";
  }
  if (
    [
      "agent",
      "task",
      "taskoutput",
      "sendmessage",
      "todocheck",
      "invoke_subagent",
      "manage_subagents",
      "send_message",
      "ask_question",
      "browser_subagent",
    ].includes(n)
  ) {
    return "代理协作";
  }
  if (n === "todowrite" || n === "todoread" || n === "manage_task" || n === "schedule") {
    return "任务清单";
  }
  return "其他";
}
