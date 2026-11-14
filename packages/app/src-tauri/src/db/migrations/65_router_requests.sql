-- Private-chat requests entering the project channel. The channel user message
-- remains the task trigger; this table only records its origin and dedup key.
CREATE TABLE router_requests (
    id TEXT PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    channel_conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    origin_conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    origin_agent_id TEXT NOT NULL REFERENCES agents(id),
    origin_turn_id TEXT NOT NULL,
    origin_tool_use_id TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE(origin_conversation_id, origin_tool_use_id)
);
CREATE INDEX idx_router_requests_channel ON router_requests(channel_conversation_id);
