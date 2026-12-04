{
  lib,
  rustPlatform,
  rustc,
  cargo,
  clippy,
  rustfmt,
  makeWrapper,
  openssl,
  pkg-config,
  runtimeTools,
  glibc,
}:

let
  manifest = builtins.fromTOML (builtins.readFile ../Cargo.toml);
  toolchain = builtins.fromTOML (builtins.readFile ../rust-toolchain.toml);
  expectedVersion = toolchain.toolchain.channel;
in
assert lib.assertMsg (lib.all (tool: tool.version == expectedVersion) [
  rustc
  cargo
  clippy
  rustfmt
]) "Rust tools from flake.lock must match rust-toolchain.toml";
rustPlatform.buildRustPackage {
  pname = "prio";
  version = manifest.workspace.package.version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../rust-toolchain.toml
      ../crates
      # A member of the workspace: Cargo reads its manifest even when only
      # prio-cli is built.
      ../xtask
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  nativeBuildInputs = [
    makeWrapper
    pkg-config
  ];
  buildInputs = [ openssl ];
  cargoBuildFlags = [
    "--package"
    "prio-cli"
  ];
  # The test suite needs PostgreSQL, a sandbox and the reference Lua. It runs
  # in the development shell and in CI, not inside this derivation.
  doCheck = false;

  postInstall = ''
    wrapProgram $out/bin/prio \
      --prefix PATH : ${lib.makeBinPath runtimeTools} \
      --set-default PRIO_STATIC_LIBC ${glibc.static}/lib
  '';

  meta = {
    description = "Prio language toolchain";
    license = with lib.licenses; [
      mit
      asl20
    ];
    mainProgram = "prio";
    platforms = lib.platforms.linux;
  };
}
