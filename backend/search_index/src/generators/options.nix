# Evaluate the NixOS option set of a nixpkgs-like flake and return it as
# a JSON-serialisable list. Used by the search-index options generator.
#
# Returns `null` when the source tree has no NixOS module system
# (no `nixos/lib/eval-config.nix`), so callers can treat that case as
# "no options" rather than an error.
{ flakeRef, system }:
let
  src = (builtins.getFlake flakeRef).outPath;
  srcPrefix = toString src + "/";
  evalConfig = src + "/nixos/lib/eval-config.nix";
  lib = import (src + "/lib");

  eval = import evalConfig {
    inherit system;
    # Silences the "stateVersion is not set" evaluation warning.
    modules = [ { system.stateVersion = lib.trivial.release; } ];
  };

  # Declarations are module file paths (or { name, url } attrsets).
  # Strip the source prefix so they read like `nixos/modules/...`.
  cleanDecl =
    d:
    let
      s = if builtins.isAttrs d then d.name or "" else toString d;
    in
    lib.removePrefix srcPrefix s;

  # Render a value that may fail to evaluate (e.g. a default that refers
  # to `config`) without aborting the whole evaluation.
  safe =
    v:
    let
      r = builtins.tryEval (builtins.deepSeq v v);
    in
    if r.success then r.value else null;

  toEntry = opt: {
    inherit (opt) name;
    description = safe (opt.description or null);
    type = opt.type or null;
    default = safe (opt.default or null);
    example = safe (opt.example or null);
    declarations = map cleanDecl (opt.declarations or [ ]);
    readOnly = opt.readOnly or false;
  };

  docList = lib.optionAttrSetToDocList (removeAttrs eval.options [ "_module" ]);
  visible = builtins.filter (o: o.visible && !o.internal) docList;
in
if builtins.pathExists evalConfig then map toEntry visible else null
