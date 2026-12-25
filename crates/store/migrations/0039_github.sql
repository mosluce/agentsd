-- GitHub connector (github-connector D7). Numbered 0039 because 0038 is
-- taken on another branch (worktree-batch-large-work).
--
-- github_connections: one per agent. The installation was verified to
-- belong to the authorizing GitHub user (D2); the user's refresh token is
-- only ever stored as AES-256-GCM ciphertext (AAD
-- `github_connections:{tenant}:{agent}`). Disconnecting deletes the row.
CREATE TABLE github_connections (
    agent_key               TEXT    NOT NULL PRIMARY KEY,
    tenant_id               TEXT    NOT NULL,
    installation_id         INTEGER NOT NULL,
    owner_login             TEXT    NOT NULL,
    owner_id                INTEGER NOT NULL,
    owner_type              TEXT    NOT NULL CHECK (owner_type IN ('User', 'Organization')),
    github_user_id          INTEGER NOT NULL,
    encrypted_refresh_token BLOB    NOT NULL,
    created_at              TEXT    NOT NULL,
    updated_at              TEXT    NOT NULL,
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);

-- agent_github_repos: the repos an agent created, keyed by GitHub's numeric
-- repo id so renames and transfers keep working (D4). Kept when the agent
-- disconnects; removed only by a member in the console or with the agent.
CREATE TABLE agent_github_repos (
    agent_key  TEXT    NOT NULL,
    tenant_id  TEXT    NOT NULL,
    repo_id    INTEGER NOT NULL,
    full_name  TEXT    NOT NULL,
    visibility TEXT    NOT NULL CHECK (visibility IN ('private', 'public')),
    pages_url  TEXT,
    created_at TEXT    NOT NULL,
    updated_at TEXT    NOT NULL,
    PRIMARY KEY (agent_key, repo_id),
    FOREIGN KEY (tenant_id, agent_key) REFERENCES agents (tenant_id, agent_key) ON DELETE CASCADE
);

CREATE INDEX agent_github_repos_by_created ON agent_github_repos (agent_key, created_at);
