-- SQLite schema for lm-swarm daemon persistent state.
-- Applied on Store::open via CREATE TABLE IF NOT EXISTS.

PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA busy_timeout = 5000;

CREATE TABLE IF NOT EXISTS nodes (
    node_id    TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    os         TEXT NOT NULL,
    arch       TEXT NOT NULL,
    trust      INTEGER NOT NULL DEFAULT 0,   -- TrustState as i32
    online     INTEGER NOT NULL DEFAULT 1,
    last_seen  INTEGER NOT NULL,
    hardware   TEXT                          -- JSON serialized hardware snapshot
);

CREATE TABLE IF NOT EXISTS roles (
    role        TEXT PRIMARY KEY,
    description TEXT
);

CREATE TABLE IF NOT EXISTS node_roles (
    node_id TEXT NOT NULL,
    role    TEXT NOT NULL,
    PRIMARY KEY (node_id, role),
    FOREIGN KEY (node_id) REFERENCES nodes(node_id),
    FOREIGN KEY (role) REFERENCES roles(role)
);

CREATE TABLE IF NOT EXISTS kv (
    k   TEXT PRIMARY KEY,
    v   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS metrics (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id     TEXT NOT NULL,
    metric      TEXT NOT NULL,
    value       REAL NOT NULL,
    recorded_at INTEGER NOT NULL,
    FOREIGN KEY (node_id) REFERENCES nodes(node_id)
);

CREATE INDEX IF NOT EXISTS idx_metrics_node_time
    ON metrics(node_id, recorded_at);

CREATE TABLE IF NOT EXISTS routing_log (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id   TEXT NOT NULL,
    model        TEXT NOT NULL,
    selected_node TEXT NOT NULL,
    score        REAL NOT NULL,
    reason       TEXT NOT NULL,
    decided_at   INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_routing_request
    ON routing_log(request_id);

CREATE INDEX IF NOT EXISTS idx_routing_time
    ON routing_log(decided_at);

CREATE TABLE IF NOT EXISTS workflows (
    id          TEXT PRIMARY KEY,
    status      TEXT NOT NULL,
    body        TEXT NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS peer_endpoints (
    node_id        TEXT NOT NULL,
    address        TEXT NOT NULL,
    api_port       INTEGER NOT NULL,
    inference_port INTEGER NOT NULL DEFAULT 1234,
    rpc_port       INTEGER NOT NULL DEFAULT 0,
    interface_name TEXT,
    network_type   TEXT NOT NULL DEFAULT 'unknown',
    verified       INTEGER NOT NULL DEFAULT 0,
    last_seen      INTEGER NOT NULL,
    host_label     TEXT,
    PRIMARY KEY (node_id, address, api_port)
);

CREATE TABLE IF NOT EXISTS node_settings (
    node_id           TEXT PRIMARY KEY,
    pinned_models     TEXT NOT NULL DEFAULT '[]',
    lock_loaded_model INTEGER NOT NULL DEFAULT 0,
    mcp_allowlist     TEXT NOT NULL DEFAULT '[]',
    mcp_denylist      TEXT NOT NULL DEFAULT '[]',
    draining          INTEGER NOT NULL DEFAULT 0,
    max_concurrency   INTEGER
);

CREATE TABLE IF NOT EXISTS manual_peers (
    address  TEXT PRIMARY KEY,
    added_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS schema_migrations (
    version    INTEGER PRIMARY KEY,
    name       TEXT NOT NULL,
    applied_at INTEGER NOT NULL
);
