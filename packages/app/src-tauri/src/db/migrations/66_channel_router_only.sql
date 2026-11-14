-- Retire the selectable election/coordinator mode. Upgrade projections and append
-- a cutover fact atomically; never rewrite historical messages or events.
-- The event seq is the execution boundary: old requests remain readable, but an
-- upgrade must not replay them. A user can explicitly quote and resubmit a task.
INSERT INTO session_events (session_id, seq, kind, actor, turn_id, message_id, payload)
SELECT c.id,
       (SELECT COALESCE(MAX(e.seq), 0) + 1 FROM session_events e WHERE e.session_id = c.id),
       'channel_router_migrated', 'system:router_upgrade', NULL,
       (SELECT m.id FROM messages m WHERE m.conversation_id = c.id AND m.role = 'user'
        ORDER BY m.rowid DESC LIMIT 1),
       json_object('v', 1, 'from_mode', 'legacy', 'to_mode', 'router',
                   'migration_version', 66, 'project_id', c.project_id,
                   'last_user_rowid', COALESCE((SELECT MAX(m.rowid) FROM messages m
                       WHERE m.conversation_id = c.id AND m.role = 'user'), 0),
                   'history_policy', 'preserve_without_replay')
FROM conversations c
WHERE c.kind = 'channel' AND c.router_mode = 0;

UPDATE conversations SET router_mode = 1 WHERE kind = 'channel' AND router_mode = 0;
