-- Minimal layout without per-model usage, messages, cost, or cache columns.
CREATE TABLE sessions (
  id TEXT PRIMARY KEY,
  source TEXT NOT NULL,
  model TEXT,
  started_at REAL NOT NULL,
  input_tokens INTEGER DEFAULT 0,
  output_tokens INTEGER DEFAULT 0
);
INSERT INTO sessions VALUES
  ('hermes-minimal', 'cli', 'openai/gpt-6.2-sol', 1785000400.0, 700, 90);
