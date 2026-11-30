{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib)
    mkEnableOption
    mkPackageOption
    mkOption
    mkIf
    mkDefault
    mkMerge
    types
    optional
    optionalAttrs
    mapAttrsToList
    ;

  cfg = config.services.eka-ci;
  settingsFormat = pkgs.formats.toml { };

  filterNulls =
    v:
    if builtins.isAttrs v then
      lib.mapAttrs (_: filterNulls) (lib.filterAttrs (_: x: x != null) v)
    else if builtins.isList v then
      map filterNulls (builtins.filter (x: x != null) v)
    else
      v;

  # Permission submodule reused for both caches and github_apps.
  permissionsType = types.submodule {
    options = {
      allow_all = mkOption {
        type = types.bool;
        default = true;
        description = ''
          When `true`, ignores {option}`allowed_repos` and
          {option}`allowed_branches` and grants access to every repository
          and branch.
        '';
      };
      allowed_repos = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "myorg/*" ];
        description = ''
          Glob patterns of `owner/repo` strings that are permitted to use this
          entry. Ignored when {option}`allow_all` is `true`.
        '';
      };
      allowed_branches = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [
          "main"
          "release/*"
        ];
        description = ''
          Glob patterns of branch names permitted to use this entry. Ignored
          when {option}`allow_all` is `true`.
        '';
      };
    };
  };

  # Per-cache submodule. Credentials are kept freeform so all 10 credential
  # source variants serialise correctly without an exhaustive Nix encoding.
  cacheType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      id = mkOption {
        type = types.str;
        example = "production-s3";
        description = "Cache identifier referenced from `.ekaci/config.json`.";
      };
      cache_type = mkOption {
        type = types.enum [
          "nix-copy"
          "cachix"
          "attic"
        ];
        example = "nix-copy";
        description = "Backend type for this cache.";
      };
      destination = mkOption {
        type = types.str;
        example = "s3://my-bucket/nix-cache?region=us-east-1";
        description = ''
          Destination URL passed to the chosen backend. Validated for SSRF
          unless {option}`settings.security.allow_private_cache_hosts` is set.
        '';
      };
      credentials = mkOption {
        type = settingsFormat.type;
        example = {
          env = {
            vars = [
              "AWS_ACCESS_KEY_ID"
              "AWS_SECRET_ACCESS_KEY"
            ];
          };
        };
        description = ''
          Credential source. One of:

          - `{ env = { vars = [ ... ]; }; }`
          - `{ file = { path = "/etc/..."; }; }`
          - `{ aws-profile = { profile = "..."; }; }`
          - `{ cachix-token = { env_var = "..."; }; }`
          - `{ vault = { address; secret_path; mount ? "secret"; token_env ? "VAULT_TOKEN"; namespace ? null; }; }`
          - `{ aws-secrets-manager = { secret_name; region ? null; }; }`
          - `{ systemd-credential = { name = "..."; }; }`
          - `"instance-metadata"`
          - `{ github-app-key-file = { app_id_env; key_file; }; }`
          - `"none"`

          Prefer `systemd-credential` paired with the top-level
          {option}`services.eka-ci.credentials` option to keep secrets out of
          the world-readable Nix store.
        '';
      };
      permissions = mkOption {
        type = permissionsType;
        default = { };
        description = "Repository/branch access control for this cache.";
      };
    };
  };

  githubAppType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      id = mkOption {
        type = types.str;
        example = "main";
        description = "GitHub App identifier referenced from per-app permission lookups.";
      };
      credentials = mkOption {
        type = settingsFormat.type;
        example = {
          file = {
            path = "/etc/eka-ci/github-app.json";
          };
        };
        description = ''
          Credential source. Same shape as
          {option}`services.eka-ci.settings.caches.*.credentials`.
        '';
      };
      permissions = mkOption {
        type = permissionsType;
        default = { };
        description = "Repository/branch access control for this GitHub App.";
      };
    };
  };

  giteaInstanceType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      domain = mkOption {
        type = types.str;
        example = "gitea.example.com";
        description = "Gitea instance domain (without protocol).";
      };
      token = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Gitea access token. **Avoid setting this in Nix** — values
          here end up in the world-readable Nix store. Use
          {option}`services.eka-ci.environmentFile` to supply
          `GITEA_TOKEN` instead (for single instance) or configure
          tokens via systemd credentials.
        '';
      };
    };
  };

  gitlabInstanceType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      domain = mkOption {
        type = types.str;
        example = "gitlab.com";
        description = "GitLab instance domain (without protocol).";
      };
      token = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          GitLab project access token. **Avoid setting this in Nix** —
          values here end up in the world-readable Nix store. Use
          {option}`services.eka-ci.environmentFile` to supply
          `GITLAB_TOKEN` instead (for single instance) or configure
          tokens via systemd credentials.
        '';
      };
    };
  };

  adminType = types.submodule {
    options = {
      username = mkOption {
        type = types.str;
        example = "octocat";
        description = "GitHub login of the admin.";
      };
      github_id = mkOption {
        type = types.ints.positive;
        example = 583231;
        description = ''
          Numeric GitHub user id, matched on login (usernames can change).
          Look it up with `gh api users/<username> -q .id`.
        '';
      };
    };
  };

  webType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      address = mkOption {
        type = types.str;
        default = "127.0.0.1";
        description = "IPv4 address the HTTP server binds to.";
      };
      port = mkOption {
        type = types.port;
        default = 3030;
        description = "TCP port the HTTP server binds to.";
      };
      static_dir = mkOption {
        type = types.nullOr types.path;
        default = "${cfg.package}/share/eka-ci/static";
        defaultText = lib.literalExpression ''"''${config.services.eka-ci.package}/share/eka-ci/static"'';
        description = ''
          Directory containing static frontend files (HTML, CSS, JS).
          Defaults to the web UI bundled with the package. If null, the
          server falls back to $XDG_DATA_HOME/ekaci/static.
          Note: bundle_path is a deprecated alias for static_dir.
        '';
      };
      allowed_origins = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "https://app.example.com" ];
        description = ''
          CORS allow-list. Each entry must be a fully-qualified `http://` or
          `https://` origin with no path, query, fragment, or `*` wildcard.
          An empty list rejects all cross-origin requests.
        '';
      };
    };
  };

  unixType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      socket_path = mkOption {
        type = types.nullOr types.path;
        default = null;
        description = ''
          Unix domain socket the CLI client connects to. When `null` the
          server falls back to `$XDG_RUNTIME_DIR/ekaci/ekaci.socket`, which
          under this module resolves to `/run/eka-ci/ekaci/ekaci.socket`.
        '';
      };
    };
  };

  metricsType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      token_file = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "/run/credentials/eka-ci.service/metrics-token";
        description = ''
          File containing a static bearer token accepted by `/v1/metrics`,
          for Prometheus scrapers. Use {option}`services.eka-ci.credentials`
          to load it, or set `EKACI_METRICS_TOKEN` via
          {option}`services.eka-ci.environmentFile`. Admin web-UI logins
          are always accepted too.
        '';
      };
      public = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Serve `/v1/metrics` without authentication. Only enable this when
          the HTTP listener is unreachable from untrusted networks.
        '';
      };
    };
  };

  oauthType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      client_id = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          GitHub OAuth client ID. May also be supplied via the
          `GITHUB_OAUTH_CLIENT_ID` environment variable (preferred — see
          {option}`services.eka-ci.environmentFile`).
        '';
      };
      client_secret = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          GitHub OAuth client secret. **Avoid setting this in Nix** — values
          here end up in the world-readable Nix store. Use
          {option}`services.eka-ci.environmentFile` to supply
          `GITHUB_OAUTH_CLIENT_SECRET` instead.
        '';
      };
      redirect_url = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          OAuth callback URL. Defaults to
          `http://{web.address}:{web.port}/github/auth/callback` when unset.
        '';
      };
      jwt_secret = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          JWT signing secret. **Avoid setting this in Nix.** Provide
          `JWT_SECRET` via {option}`services.eka-ci.environmentFile`. When
          omitted entirely, the server generates an ephemeral 256-bit secret
          on each start (sessions invalidate across restarts).
        '';
      };
    };
  };

  securityType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      max_hook_timeout_seconds = mkOption {
        type = types.ints.between 1 86400;
        default = 300;
        description = "Maximum wall-clock time, in seconds, that any post-build hook is allowed to run.";
      };
      audit_hooks = mkOption {
        type = types.bool;
        default = true;
        description = "Emit structured audit log records every time a hook runs.";
      };
      webhook_secret = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          GitHub webhook HMAC secret. **Avoid setting this in Nix.** Provide
          `GITHUB_WEBHOOK_SECRET` via
          {option}`services.eka-ci.environmentFile`.

          The server refuses to start if no webhook secret is available
          unless {option}`allow_insecure_webhooks` is `true`.
        '';
      };
      allow_insecure_webhooks = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Allow the server to start without a webhook secret. Intended for
          local development only; never enable in production.
        '';
      };
      allow_private_cache_hosts = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Allow cache destinations whose DNS resolves to private/loopback
          addresses. Disables built-in SSRF protection; only enable in
          trusted, isolated networks.
        '';
      };
    };
  };

  evalType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      timeout_secs = mkOption {
        type = types.ints.between 10 86400;
        default = 1800;
        description = ''
          Wall-clock limit, in seconds, for one `iets eval-jobs` run. The
          whole evaluation sandbox is killed when it elapses.
        '';
      };
      memory_limit_mb = mkOption {
        type = types.ints.between 1024 1048576;
        default = 8192;
        description = ''
          Memory threshold, in MiB, for `iets eval-jobs` workers
          (`--max-memory-size`): a worker whose resident memory exceeds it is
          replaced after its current job. This is not a hard cap; set
          `MemoryMax` on the service for one.
        '';
      };
      provenance = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Pass `--provenance` to `iets eval-jobs`, adding source position
          (`file:line:col`) to each job in the eval output.
        '';
      };
    };
  };

  sandboxType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      network_allow = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "10.20.0.5/32" ];
        description = ''
          IPv4 prefixes that sandboxes with network access (evaluation,
          dev-shell capture, checks with `allow_network`) may reach despite
          the built-in deny list of private, link-local, CGNAT and reserved
          ranges and the server's own addresses.
        '';
      };
      network_deny = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = "Additional IPv4 prefixes made unreachable from sandboxes.";
      };
      helper_path = mkOption {
        type = types.nullOr types.path;
        default = null;
        description = ''
          Path to `ekaci-sandbox-helper`. When `null` the server uses the
          helper installed next to its own binary.
        '';
      };
    };
  };

  checksType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      timeout_secs = mkOption {
        type = types.ints.between 10 86400;
        default = 1800;
        description = ''
          Wall-clock limit, in seconds, for one repository check command. The
          whole sandbox is killed when it elapses.
        '';
      };
      memory_limit_mb = mkOption {
        type = types.ints.between 1024 1048576;
        default = 8192;
        description = ''
          Address-space limit (`RLIMIT_AS`), in MiB, for every process of a
          check.
        '';
      };
    };
  };

  searchIndexType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      enabled = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Whether search index generation is enabled. Defaults to `true` when
          the `[search_index]` section is present.
        '';
      };
      destination = mkOption {
        type = types.str;
        example = "s3://my-bucket/indexes";
        description = ''
          Storage destination for uploading generated indexes. Supports:

          - `s3://bucket/prefix` — upload via `aws s3 cp`
          - A local filesystem path — write files directly

          When using S3, configure {option}`credentials` to provide
          authentication.
        '';
      };
      public_url = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "https://indexes.example.com";
        description = ''
          Publicly-reachable base URL where the uploaded indexes are served
          (e.g. a CloudFront distribution in front of the S3 bucket, or a
          static file server).

          Exposed through the `GET /v1/search-index` API endpoint so
          third-party tools can discover index locations without out-of-band
          configuration. Clients fetch indexes at
          `{public_url}/{channel_name}/search.db.zst`.
        '';
      };
      credentials = mkOption {
        type = settingsFormat.type;
        default = "none";
        example = {
          aws-profile = {
            profile = "default";
          };
        };
        description = ''
          Credential source for upload authentication. Same shape as
          {option}`services.eka-ci.settings.caches.*.credentials`.
          Defaults to `"none"` (no authentication).
        '';
      };
      channels = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = ''
          List of channel IDs that trigger index generation. When empty (the
          default), indexes are generated for every promoted channel.
        '';
      };
    };
  };

  grpcType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      enabled = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Whether the gRPC endpoint is served. Defaults to `true` when the
          `[grpc]` section is present.
        '';
      };
      listen = mkOption {
        type = types.str;
        example = "127.0.0.1:50051";
        description = "Socket address the gRPC endpoint listens on.";
      };
      token_file = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "/run/credentials/eka-ci.service/grpc-token";
        description = ''
          File containing the shared token builders must present on `Join`
          (`authorization: Bearer <token>`). Required unless
          {option}`listen` is a loopback address. Use
          {option}`services.eka-ci.credentials` to load it, or set
          `EKACI_GRPC_TOKEN` via {option}`services.eka-ci.environmentFile`
          instead.
        '';
      };
    };
  };

  channelType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      forge = mkOption {
        type = types.enum [ "github" ];
        default = "github";
        example = "github";
        description = ''
          Git forge type for this release channel. Only GitHub is supported
          for promotion in this release.
        '';
      };
      owner = mkOption {
        type = types.str;
        example = "myorg";
        description = "Repository owner/organization.";
      };
      repo = mkOption {
        type = types.str;
        example = "myrepo";
        description = "Repository name.";
      };
      name = mkOption {
        type = types.str;
        example = "stable";
        description = ''
          Channel name. Used in GitHub check run titles (`release/{name}`)
          and CLI status queries.
        '';
      };
      tracking_branch = mkOption {
        type = types.str;
        example = "master";
        description = "Branch to monitor for new commits to promote.";
      };
      target_branch = mkOption {
        type = types.str;
        example = "ekapkgs-stable";
        description = ''
          Branch to fast-forward when promotion criteria are met. The GitHub
          App/GitLab token/Gitea token must have write access to this branch.
        '';
      };
      required = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [
          "coreutils"
          "bash"
          "gcc"
        ];
        description = ''
          Job attribute names that MUST succeed for promotion. Job names must
          match `.ekaci/config.json` exactly. If any required job fails or is
          interrupted, the channel enters Blocked status and will not promote.
        '';
      };
      packages = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [
          "firefox"
          "chromium"
        ];
        description = ''
          Job attribute names that must reach a terminal state (success,
          failure, or interrupted) before promotion. Unlike `required`, these
          jobs are allowed to fail without blocking promotion. Useful for
          tracking optional packages that should be built but aren't critical.
        '';
      };
      dry_run = mkOption {
        type = types.bool;
        default = false;
        description = ''
          When `true`, the channel performs all evaluation logic but skips the
          actual git push to `target_branch`. Useful for testing channel
          configuration without affecting production branches.
        '';
      };
    };
  };

  settingsType = types.submodule {
    freeformType = settingsFormat.type;
    options = {
      web = mkOption {
        type = webType;
        default = { };
        description = "HTTP server settings.";
      };
      unix = mkOption {
        type = unixType;
        default = { };
        description = "Unix-domain-socket settings used by the CLI client.";
      };
      oauth = mkOption {
        type = oauthType;
        default = { };
        description = "OAuth settings for the (optional) web UI.";
      };
      security = mkOption {
        type = securityType;
        default = { };
        description = "Security-related settings.";
      };
      metrics = mkOption {
        type = metricsType;
        default = { };
        description = "Who may scrape the Prometheus endpoint `/v1/metrics`.";
      };
      eval = mkOption {
        type = evalType;
        default = { };
        description = ''
          Evaluation sandbox settings. Every `iets eval-jobs` run happens inside
          bubblewrap + landlock with a cleared environment; see
          `docs/server-configuration.md`.
        '';
      };
      sandbox = mkOption {
        type = sandboxType;
        default = { };
        description = ''
          Network policy shared by every sandbox with network access; see
          `docs/server-configuration.md`.
        '';
      };
      checks = mkOption {
        type = checksType;
        default = { };
        description = "Limits for repository check commands.";
      };

      db_path = mkOption {
        type = types.nullOr types.path;
        default = null;
        description = ''
          SQLite database path. When `null` the server falls back to
          `$XDG_DATA_HOME/ekaci/sqlite.db` which, under this module, resolves
          to `/var/lib/eka-ci/ekaci/sqlite.db`.
        '';
      };
      logs_dir = mkOption {
        type = types.nullOr types.path;
        default = null;
        description = ''
          Directory where build logs are stored. When `null` the server
          falls back to `$XDG_DATA_HOME/ekaci/build-logs`.
        '';
      };
      require_approval = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Only build PRs whose author is on the approved-users list (which
          includes {option}`settings.admins`). Disable to build every PR.
        '';
      };
      merge_queue_require_approval = mkOption {
        type = types.bool;
        default = false;
        description = "Require approval before building entries pulled from the GitHub merge queue.";
      };
      admins = mkOption {
        type = types.listOf adminType;
        default = [ ];
        example = [
          {
            username = "octocat";
            github_id = 583231;
          }
        ];
        description = ''
          GitHub users who are always admins. On every startup they are
          added to the PR-approval allow-list and promoted to admin, and
          they are granted admin when they log in to the web UI. This keeps
          a freshly created database from being left without an admin.
        '';
      };
      build_no_output_timeout_seconds = mkOption {
        type = types.ints.between 30 86400;
        default = 1200;
        description = "Number of seconds with no build output after which a build is considered hung.";
      };
      build_max_duration_seconds = mkOption {
        type = types.ints.between 60 604800;
        default = 14400;
        description = "Hard upper bound, in seconds, on total build wall-clock time.";
      };
      graph_lru_capacity = mkOption {
        type = types.ints.positive;
        default = 100000;
        description = ''
          Capacity of the in-memory derivation-graph LRU cache, in nodes.
          See `docs/lru-cache-tuning.md` for sizing guidance.
        '';
      };
      default_merge_method = mkOption {
        type = types.enum [
          "merge"
          "squash"
          "rebase"
        ];
        default = "squash";
        description = "Default merge method used for auto-merges and the `@eka-ci merge` PR comment command when no method is given.";
      };
      caches = mkOption {
        type = types.listOf cacheType;
        default = [ ];
        description = "List of binary caches the server may push to.";
      };
      github_apps = mkOption {
        type = types.listOf githubAppType;
        default = [ ];
        description = "List of GitHub Apps the server authenticates as.";
      };
      gitea_instances = mkOption {
        type = types.listOf giteaInstanceType;
        default = [ ];
        description = ''
          List of Gitea instances the server integrates with. Each instance
          requires a domain and access token. Supports both Gitea.com and
          self-hosted instances.
        '';
      };
      gitlab_instances = mkOption {
        type = types.listOf gitlabInstanceType;
        default = [ ];
        description = ''
          List of GitLab instances the server integrates with. Each instance
          requires a domain and project access token. Supports both GitLab.com
          and self-hosted instances.
        '';
      };
      channels = mkOption {
        type = types.attrsOf channelType;
        default = { };
        description = ''
          Release channels for automated continuous delivery, keyed by an
          arbitrary identifier. Each channel monitors a tracking branch and
          fast-forwards a target branch when specified jobs succeed.

          See <https://github.com/ekala-project/eka-ci/blob/master/backend/docs/channels.md>
          for detailed configuration and operational guidance.
        '';
      };
      grpc = mkOption {
        type = types.nullOr grpcType;
        default = null;
        example = lib.literalExpression ''
          {
            listen = "0.0.0.0:50051";
            token_file = "/run/credentials/eka-ci.service/grpc-token";
          }
        '';
        description = ''
          Experimental gRPC builder-registration endpoint. Builders can
          `Join` and hold an `OpenTunnel` stream open, but no builds are
          dispatched over gRPC yet: builds still run through `nix-build` and
          the Nix remote builders (`nix.buildMachines`). The port is not opened in the
          firewall automatically.

          Set to `null` (the default) to not start a gRPC server.
        '';
      };
      search_index = mkOption {
        type = types.nullOr searchIndexType;
        default = null;
        example = lib.literalExpression ''
          {
            destination = "s3://my-bucket/indexes";
            credentials.aws-profile.profile = "default";
          }
        '';
        description = ''
          Search index generation configuration. When set, the server produces
          a zstd-compressed SQLite database (`search.db.zst`) with FTS5 indexes
          after each channel promotion and uploads it to {option}`destination`.

          The database contains packages, all installed files, and configuration
          options. It powers tab completion (`ekapkgs home packages add <TAB>`)
          and search (`ekapkgs search packages <query>`, `ekapkgs search files <query>`)
          in the ekapkgs CLI, replacing the slow `nix search nixpkgs --json ^`
          fallback with instant lookups.

          Set to `null` (the default) to disable index generation entirely.
        '';
      };
    };
  };
in
{
  options.services.eka-ci = {
    enable = mkEnableOption "EkaCI, a Nix-aware Continuous Integration server";

    package = mkPackageOption pkgs "eka-ci" { };

    user = mkOption {
      type = types.str;
      default = "eka-ci";
      description = ''
        User the service runs as when {option}`dynamicUser` is `false`.
        Ignored when `dynamicUser = true`.
      '';
    };

    group = mkOption {
      type = types.str;
      default = "eka-ci";
      description = ''
        Group the service runs as when {option}`dynamicUser` is `false`.
        Ignored when `dynamicUser = true`.
      '';
    };

    dynamicUser = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Use systemd's `DynamicUser=` to run the service under an ephemeral
        user/group. Recommended unless you need a stable UID for filesystem
        permissions on shared storage.
      '';
    };

    openFirewall = mkOption {
      type = types.bool;
      default = false;
      description = "Open {option}`settings.web.port` in the system firewall.";
    };

    environmentFile = mkOption {
      type = types.nullOr types.path;
      default = null;
      example = "/run/secrets/eka-ci.env";
      description = ''
        Path to a file passed to systemd as `EnvironmentFile=`. Use this to
        provide secrets such as `GITHUB_WEBHOOK_SECRET`,
        `GITHUB_OAUTH_CLIENT_SECRET`, `JWT_SECRET`, `VAULT_TOKEN`, AWS keys,
        and any environment variables referenced from
        {option}`settings.caches.*.credentials.env.vars`. The file is read
        by systemd at start time and never enters the Nix store.
      '';
    };

    credentials = mkOption {
      type = types.attrsOf types.path;
      default = { };
      example = lib.literalExpression ''
        {
          github-app-key = "/run/secrets/github-app.json";
          s3-creds       = "/run/secrets/s3.json";
        }
      '';
      description = ''
        Map of credential name to file path, wired through systemd's
        `LoadCredential=`. Each entry becomes available inside the unit at
        `$CREDENTIALS_DIRECTORY/<name>` and can be referenced from
        `ekaci.toml` via the `systemd-credential` credential source, e.g.

        ```nix
        services.eka-ci.settings.github_apps = [
          {
            id = "main";
            credentials.systemd-credential.name = "github-app-key";
          }
        ];
        ```
      '';
    };

    extraEnvironment = mkOption {
      type = types.attrsOf types.str;
      default = { };
      example = {
        RUST_LOG = "eka_ci_server=debug,info";
      };
      description = "Additional `Environment=` entries passed to the systemd unit.";
    };

    settings = mkOption {
      type = settingsType;
      default = { };
      description = ''
        Configuration for EkaCI, serialised verbatim to `ekaci.toml`. The
        submodule is freeform: any key not explicitly modelled here is still
        accepted and forwarded as-is to the TOML output.
      '';
    };
  };

  config = mkIf cfg.enable {
    # The eka-ci overlay must be applied by the caller (the flake's
    # nixosModules.daemon bundles it automatically).

    networking.firewall.allowedTCPPorts = lib.optional cfg.openFirewall cfg.settings.web.port;

    users.users = optionalAttrs (!cfg.dynamicUser) {
      ${cfg.user} = {
        isSystemUser = true;
        group = cfg.group;
        home = "/var/lib/eka-ci";
      };
    };

    users.groups = optionalAttrs (!cfg.dynamicUser) {
      ${cfg.group} = { };
    };

    warnings =
      optional
        (
          cfg.settings.security.webhook_secret == null
          && !cfg.settings.security.allow_insecure_webhooks
          && cfg.environmentFile == null
        )
        ''
          services.eka-ci: no webhook secret is configured. Set one of:
            - services.eka-ci.settings.security.webhook_secret (not recommended; ends up in the Nix store)
            - services.eka-ci.environmentFile (file containing GITHUB_WEBHOOK_SECRET=...)
            - services.eka-ci.settings.security.allow_insecure_webhooks = true (development only)
          The server will refuse to start without one of these.
          Note: The same webhook secret is used for GitHub, GitLab, and Gitea webhooks.
        '';

    systemd.services.eka-ci = {
      description = "EkaCI server";
      after = [ "network.target" ];
      wantedBy = [ "multi-user.target" ];

      path = [
        pkgs.bubblewrap
        pkgs.passt
        config.nix.package
        pkgs.iets
        pkgs.git
      ];

      serviceConfig = mkMerge [
        (
          let
            conf = settingsFormat.generate "ekaci.toml" (filterNulls cfg.settings);
          in
          {
            ExecStart = "${cfg.package}/bin/eka_ci_server --config-file ${conf}";

            Restart = "on-failure";
            RestartSec = 5;

            # The server runs hundreds of concurrent nix/nix-store children
            # plus SQLite and HTTP connections; the default soft limit of
            # 1024 open files is exhausted ("Too many open files").
            LimitNOFILE = mkDefault 65536;

            WorkingDirectory = "%S/%p";
            StateDirectory = "%p";
            RuntimeDirectory = "%p";
            RuntimeDirectoryMode = "0700";
            LogsDirectory = "%p";

            Environment = [
              "XDG_RUNTIME_DIR=/run/%p"
              "XDG_DATA_HOME=/var/lib/%p"
            ]
            ++ mapAttrsToList (k: v: "${k}=${v}") cfg.extraEnvironment;
          }
        )

        (mkIf (cfg.environmentFile != null) {
          EnvironmentFile = cfg.environmentFile;
        })

        (mkIf (cfg.credentials != { }) {
          LoadCredential = mapAttrsToList (n: p: "${n}:${p}") cfg.credentials;
        })

        (
          if cfg.dynamicUser then
            {
              DynamicUser = true;
            }
          else
            {
              User = cfg.user;
              Group = cfg.group;
            }
        )

        # Hardening
        {
          NoNewPrivileges = true;
          ProtectSystem = "strict";
          ProtectHome = true;
          PrivateTmp = true;
          PrivateDevices = true;
          DevicePolicy = "closed";
          BindPaths = [ "/dev/net/tun" ];
          DeviceAllow = [ "/dev/net/tun rw" ];
          ProtectControlGroups = true;
          ProtectKernelModules = true;
          ProtectKernelTunables = false;
          ProtectKernelLogs = false;
          ProtectHostname = false;
          ProtectClock = true;
          ProtectProc = "invisible";
          ProcSubset = "all";
          RestrictNamespaces = false;
          RestrictRealtime = true;
          RestrictSUIDSGID = true;
          RestrictAddressFamilies = [
            "AF_UNIX"
            "AF_INET"
            "AF_INET6"
            "AF_NETLINK"
          ];
          LockPersonality = true;
          MemoryDenyWriteExecute = true;
          SystemCallArchitectures = "native";
          SystemCallFilter = [
            "@system-service"
            "~@privileged"
            "~@resources"
            "@mount"
            "capset"
            "setrlimit"
            "@setuid"
            "sethostname"
          ];
          CapabilityBoundingSet = [ ];
          AmbientCapabilities = [ ];
          UMask = "0077";
        }
      ];
    };
  };
}
