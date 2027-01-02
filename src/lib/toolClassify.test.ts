import { describe, expect, it } from "vitest";
import { classifyTool } from "./toolClassify";

describe("classifyTool", () => {
  it("classifies double-underscore, single-underscore, legacy, lazy, and eager dsh MCP tools as MCP", () => {
    for (const name of [
      "mcp__figma__use_figma",
      "mcp_chrome_devtools_evaluate_script",
      "mcp_computer_use_click",
      "mcp_tool",
      "MCP_TOOL",
      "call_mcp_tool",
      "list_resources",
      "read_resource",
      "dsh_explore",
      "dsh_research",
      "dsh_verify",
      "dsh_worker_status",
    ]) {
      expect(classifyTool(name), name).toBe("MCP");
    }
  });

  it("keeps non-MCP tools in their original categories", () => {
    expect(classifyTool("run_command")).toBe("Shell");
    expect(classifyTool("read_file")).toBe("文件");
    expect(classifyTool("invoke_subagent")).toBe("代理协作");
    expect(classifyTool("unknown_custom_tool")).toBe("其他");
  });
});
