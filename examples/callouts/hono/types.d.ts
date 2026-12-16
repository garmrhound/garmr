export interface AliasTarget {
  provider: string;
  model: string;
}

export interface Identity {
  org: string;
  team: string;
  member: string;
  key: string;
}

export interface MessagePart {
  role: "system" | "developer" | "user" | "assistant";
  text: string;
}

export interface CalloutRequest {
  version: "garmr-callout/v1";
  slot: "policy";
  request_id: string;
  estimate: boolean;
  kind: "model_call";
  endpoint: "messages" | "chat_completions";
  provider: string;
  model: string;
  alias: string | null;
  alias_targets: AliasTarget[] | null;
  cost_estimate_usd: string | null;
  identity?: Identity;
  messages?: MessagePart[];
  messages_omitted?: number;
  [unknownField: string]: unknown;
}

export type CalloutAnswer =
  | { decision: "allow" }
  | { decision: "deny"; reason: string };
