# Caches Example

Pushes the outputs of successful builds to binary caches.

The repository only names caches by ID in `.ekaci/config.json`. Destinations,
credentials and permissions live in the server's `ekaci.toml`, so no secrets
are committed to the repository:

```toml
[[caches]]
id = "production-s3"
cache_type = "nix-copy"
destination = "s3://my-bucket/nix-cache?region=us-east-1"

[caches.credentials]
env = { vars = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"] }

[caches.permissions]
allow_all = false
allowed_repos = ["myorg/*"]
allowed_branches = ["main", "release/*"]

[[caches]]
id = "public-cachix"
cache_type = "cachix"
destination = "my-public-cache"
credentials = { cachix-token = { env_var = "CACHIX_AUTH_TOKEN" } }
```

A cache ID the server doesn't define is skipped with a warning.

With `allowed_branches` set, a build is pushed only if an evaluation of an
allowed branch (a push to it, or a pull request's base-branch evaluation)
references it; derivations built only for pull request heads are not pushed.
Leave `allowed_branches` empty to push pull request builds too.

Job `file` paths are absolute, with `/` meaning the repository root.

See [Repository Configuration](../../docs/repository-configuration.md#cache-references)
and [Configuring Caches](../../docs/configure-caches.md).
