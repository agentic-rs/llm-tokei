CREATE TABLE sessions (
  id TEXT PRIMARY KEY,
  source TEXT NOT NULL,
  model TEXT,
  parent_session_id TEXT,
  started_at REAL NOT NULL,
  ended_at REAL,
  api_call_count INTEGER DEFAULT 0,
  input_tokens INTEGER DEFAULT 0,
  output_tokens INTEGER DEFAULT 0,
  cache_read_tokens INTEGER DEFAULT 0,
  cache_write_tokens INTEGER DEFAULT 0,
  reasoning_tokens INTEGER DEFAULT 0,
  cwd TEXT,
  billing_provider TEXT,
  billing_mode TEXT,
  estimated_cost_usd REAL,
  actual_cost_usd REAL,
  title TEXT
);
CREATE TABLE session_model_usage (
  session_id TEXT NOT NULL,
  model TEXT NOT NULL,
  billing_provider TEXT NOT NULL DEFAULT '',
  billing_base_url TEXT NOT NULL DEFAULT '',
  billing_mode TEXT NOT NULL DEFAULT '',
  task TEXT NOT NULL DEFAULT '',
  api_call_count INTEGER NOT NULL DEFAULT 0,
  input_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens INTEGER NOT NULL DEFAULT 0,
  cache_read_tokens INTEGER NOT NULL DEFAULT 0,
  cache_write_tokens INTEGER NOT NULL DEFAULT 0,
  reasoning_tokens INTEGER NOT NULL DEFAULT 0,
  estimated_cost_usd REAL NOT NULL DEFAULT 0,
  actual_cost_usd REAL NOT NULL DEFAULT 0,
  first_seen REAL,
  last_seen REAL
);
CREATE TABLE messages (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  role TEXT NOT NULL,
  timestamp REAL NOT NULL
);

-- Hermes stores the two primary routes in the session counters.
-- Compression is separate and appears only in the detailed usage.
INSERT INTO sessions VALUES
  ('hermes-root', 'tui', 'openai/gpt-6.2-sol', NULL, 1785000000.0, 1785000100.0,
   4, 1200, 340, 500, 50, 140, '/workspace/example', 'openrouter', '', 0.01, NULL, 'Example root');
INSERT INTO session_model_usage VALUES
  ('hermes-root', 'openai/gpt-6.2-sol', 'openrouter', '', '', '',
   3, 1000, 300, 500, 50, 100, 0.01, 0, 1785000002.0, 1785000080.0),
  ('hermes-root', 'deepseek/deepseek-v4-flash', 'openrouter', '', '', '',
   1, 200, 40, 0, 0, 60, 0, 0, 1785000010.0, 1785000020.0),
  ('hermes-root', 'openai/gpt-6.2-sol', 'openrouter', '', '', 'compression',
   1, 100, 30, 0, 0, 0, 0, 0, 1785000090.0, 1785000095.0);
INSERT INTO messages (session_id, role, timestamp) VALUES
  ('hermes-root', 'user', 1785000001.0),
  ('hermes-root', 'assistant', 1785000003.0),
  ('hermes-root', 'user', 1785000050.0);

-- No per-model rows, so usage falls back to the session totals.
INSERT INTO sessions VALUES
  ('hermes-child', 'subagent', 'deepseek/deepseek-v4-flash', 'hermes-root', 1785000030.0, 1785000040.0,
   2, 300, 80, 0, 0, 20, '/workspace/example', 'openrouter', '', 0.05, 0.04, 'Example child');

-- Antigravity route with an effort suffix and millisecond timestamps.
INSERT INTO sessions VALUES
  ('hermes-route', 'tui', 'gemini-4-carbon-high', NULL, 1785000200.0, NULL,
   1, 400, 60, 100, 0, 0, '/workspace/example', 'antigravity', '', NULL, NULL, 'Example route');
INSERT INTO session_model_usage VALUES
  ('hermes-route', 'gemini-4-carbon-high', 'antigravity', '', '', '',
   1, 400, 60, 100, 0, 0, 0, 0, 1785000201000.0, 1785000210000.0);

-- Opened but never used, so it must not appear in reports.
INSERT INTO sessions VALUES
  ('hermes-unused', 'tui', 'openai/gpt-6.2-sol', NULL, 1785000300.0, NULL,
   0, 0, 0, 0, 0, 0, '/workspace/example', 'openrouter', '', NULL, NULL, 'Example unused');
