{
  lib,
  stdenv,
  rustPlatform,
  makeWrapper,
  pkg-config,
  protobuf,
  openssl,
  aws-lc,
  sqlite,
  zstd,
  elmPackages,
  nix,
  iets,
  git,
  bubblewrap,
  passt,
}:

let
  backendDir = ../backend;
  frontendDir = ../frontend;
  version = (lib.importTOML (backendDir + "/Cargo.toml")).workspace.package.version;

  frontend = stdenv.mkDerivation {
    pname = "eka-ci-frontend";
    inherit version;

    src = lib.fileset.toSource {
      root = frontendDir;
      fileset = lib.fileset.unions [
        (frontendDir + "/elm.json")
        (frontendDir + "/src")
        (frontendDir + "/static")
      ];
    };

    nativeBuildInputs = [ elmPackages.elm ];

    configurePhase = elmPackages.fetchElmDeps {
      elmPackages = import (frontendDir + "/elm-srcs.nix");
      elmVersion = elmPackages.elm.version;
      registryDat = frontendDir + "/registry.dat";
    };

    buildPhase = ''
      elm make src/Main.elm --optimize --output=static/main.js
    '';

    installPhase = ''
      cp -r static $out
    '';
  };
in
rustPlatform.buildRustPackage {
  pname = "eka-ci";
  inherit version;

  src = lib.fileset.toSource {
    root = backendDir;
    fileset = lib.fileset.difference backendDir (lib.fileset.maybeMissing (backendDir + "/target"));
  };

  cargoLock = {
    lockFile = backendDir + "/Cargo.lock";
    outputHashes = {
      "harmonia-file-core-3.3.0" = "sha256-KdCp0zdmoEptO9W/xhm9SpMVjqy3c96hVcsWPxDctqg=";
    };
  };

  nativeBuildInputs = [
    pkg-config
    protobuf
    makeWrapper
  ];

  buildInputs = [
    openssl
    aws-lc
    sqlite
    zstd
  ];

  postInstall = ''
    mkdir -p $out/share/eka-ci
    ln -s ${frontend} $out/share/eka-ci/static

    for bin in $out/bin/*; do
      wrapProgram "$bin" \
        --prefix PATH : ${
          lib.makeBinPath [
            nix
            iets
            git
            bubblewrap
            passt
          ]
        }
    done
  '';

  env = {
    OPENSSL_NO_VENDOR = "1";
  }
  // lib.optionalAttrs (stdenv.hostPlatform.isLinux && stdenv.hostPlatform.isx86_64) {
    RUSTFLAGS = "-C linker-features=-lld";
  };

  # This causes the build to occur again, but in debug mode
  doCheck = false;

  meta = {
    description = "Continuous Integration server purpose-built for Nix projects";
    homepage = "https://github.com/ekala-project/eka-ci";
    changelog = "https://github.com/ekala-project/eka-ci/blob/v${version}/CHANGELOG.md";
    license = lib.licenses.agpl3Plus;
    mainProgram = "eka_ci_server";
    platforms = lib.platforms.linux;
  };
}
