CREATE TABLE conversation_summaries (
  conversation_id TEXT PRIMARY KEY,
  title TEXT,
  workspace_uris TEXT,
  parent_conversation_id TEXT,
  nesting_depth INTEGER,
  agent_name TEXT
);
INSERT INTO conversation_summaries VALUES
  ('rewound-steps', 'Example rename', '["file:///workspace/example%20app"]', NULL, 0, NULL),
  ('subagent', 'Example listing', '["file:///workspace/example%20app"]', 'rewound-steps', 1, 'research');
