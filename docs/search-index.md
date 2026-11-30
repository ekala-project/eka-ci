# Search Index

EkaCI can publish a per-channel SQLite search database for package and
file search tools such as `ekapkgs` (tab completion, `ekapkgs search
packages`, `ekapkgs search files`). The database uses FTS5, so clients
query it directly without loading it into memory or evaluating Nix.

The feature is optional and requires [release channels][channels], which
are GitHub-only.

[channels]: https://github.com/ekala-project/eka-ci/blob/master/backend/docs/channels.md

## When it is generated

The database for a channel is regenerated:

- after `ChannelService` promotes a commit onto the channel's
  `target_branch`, and
- on any push to a channel's `target_branch`, including pushes made
  outside EkaCI.

Generation runs in `SearchIndexService` (`backend/server/src/search_index/`)
using the generators in the `backend/search_index` crate. Generation is
best-effort: if a generator fails, the database is still built and
uploaded without that table's rows.

## Configuration

Add a `[search_index]` section to `ekaci.toml`. Its presence enables the
feature.

```toml
[search_index]
destination = "s3://my-bucket/indexes"        # or a local directory path
public_url  = "https://indexes.example.com"  # optional, exposed via /v1/search-index
channels    = []                              # channel IDs; empty = all channels

[search_index.credentials]
env = { vars = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"] }
```

| Key | Default | Description |
|---|---|---|
| `enabled` | `true` | Set to `false` to keep the section but disable generation |
| `destination` | required | `s3://bucket/prefix` or a local filesystem path |
| `public_url` | none | Base URL where uploaded files are served |
| `credentials` | none | Upload credentials; same credential sources as `[caches]` |
| `channels` | `[]` | Channel IDs (`github/<owner>/<repo>/<name>`) to index; empty means all |

The NixOS module exposes the same settings as
`services.eka-ci.settings.search_index`.

## Client contract

For each channel, the server uploads one zstd-compressed file:

```
{destination}/{channel_name}/search.db.zst
```

Clients download `{public_url}/{channel_name}/search.db.zst` and
decompress it. Clients can discover the available channels with
`GET /v1/search-index`. It returns `404` when the feature is not
configured, and otherwise:

```json
{
  "public_url": "https://indexes.example.com",
  "channels": [
    { "name": "unstable", "channel_id": "github/ekacorp/ekapkgs/unstable", "url_prefix": "unstable" }
  ]
}
```

## Database schema

```sql
CREATE TABLE packages (
    attr         TEXT PRIMARY KEY,  -- e.g. "hello", "python3Packages.requests"
    pname        TEXT NOT NULL,
    version      TEXT NOT NULL,
    description  TEXT,
    outputs      TEXT,              -- JSON array; currently not populated
    main_program TEXT               -- meta.mainProgram; currently not populated
);
CREATE VIRTUAL TABLE packages_fts USING fts5(
    attr, pname, description, content='packages', content_rowid='rowid'
);

CREATE TABLE files (
    file    TEXT NOT NULL,          -- e.g. "bin/hello", "lib/libz.so.1"
    package TEXT NOT NULL,          -- attribute path
    output  TEXT NOT NULL           -- usually "out"
);
CREATE INDEX idx_files_file    ON files(file);
CREATE INDEX idx_files_package ON files(package);
CREATE VIRTUAL TABLE files_fts USING fts5(
    file, package, content='files', content_rowid='rowid'
);

CREATE TABLE options (
    name         TEXT PRIMARY KEY,
    description  TEXT,
    type         TEXT,
    default_val  TEXT,              -- JSON
    example      TEXT,              -- JSON
    declarations TEXT,              -- JSON array
    read_only    INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);
-- keys: generated_at, channel_name, nixpkgs_rev, package_count, file_count, option_count
```

### Data sources

- **packages**: `nix search <channel flake at the promoted commit> --json ^`
  for `x86_64-linux`, with the `legacyPackages.<system>.` prefix stripped.
- **files**: every file and symlink under the store outputs of the
  channel's successfully built jobs at that commit.
- **metadata**: `nixpkgs_rev` holds the indexed commit SHA.

### Current limitations

- **The `options` table is always empty** (and `option_count` is `0`).
  There is no options generator yet, but the table is part of the schema so
  clients can rely on it existing.
- `packages.outputs` and `packages.main_program` are not populated yet.
- Packages are indexed for `x86_64-linux` only.
