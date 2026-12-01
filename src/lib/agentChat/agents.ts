// Picks the protocol for the agent from the shared chat engine (vendor/beckwell-ai-chat)
import { createClaudeProtocol } from "$ai-chat/claude.ts";
import { createCodexProtocol } from "$ai-chat/codex.ts";
import type { ChatHost, ChatProtocol, ProtocolOptions } from "$ai-chat/types.ts";

export type ChatAgent = "claude" | "codex";

const CLIENT_INFO = { name: "queryfolio", title: "Queryfolio", version: "0" };

export function createProtocol(agent: ChatAgent, host: ChatHost, options: ProtocolOptions): ChatProtocol {
  return agent === "codex"
    ? createCodexProtocol(host, { clientInfo: CLIENT_INFO, ...options })
    : createClaudeProtocol(host, options);
}
