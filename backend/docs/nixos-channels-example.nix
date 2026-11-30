{ config, pkgs, ... }:

{
  # Example NixOS configuration for EkaCI release channels
  services.eka-ci = {
    enable = true;

    settings = {
      # ... other settings ...

      # Release channels, keyed by an arbitrary identifier.
      # Only GitHub is supported for promotion.
      channels = {
        stable = {
          owner = "myorg";
          repo = "nixpkgs";
          name = "stable";
          tracking_branch = "master";
          target_branch = "ekapkgs-stable";
          required = [
            "coreutils"
            "bash"
            "gcc"
          ];
          packages = [
            "firefox"
            "chromium"
          ];
        };

        beta = {
          owner = "myorg";
          repo = "nixpkgs";
          name = "beta";
          tracking_branch = "staging";
          target_branch = "ekapkgs-beta";
          required = [
            "coreutils"
            "bash"
          ];
          dry_run = true; # Test mode - evaluation only, no push
        };
      };

      # GitHub App the server authenticates as (needs contents: write to
      # fast-forward the target branch).
      github_apps = [
        {
          id = "main";
          credentials = {
            file = {
              path = "/run/secrets/github-app.json";
            };
          };
        }
      ];
    };
  };
}
