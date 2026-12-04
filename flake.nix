{
  description = "Prio: an AI-first indexing and scripting language";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs =
    { self, nixpkgs }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;
      pkgsFor = system: import nixpkgs { inherit system; };

      # Tools a Prio installation needs at run time: the pinned compiler and a
      # linker to build programs, the sandbox and limit tools to run them, and
      # PostgreSQL for the index and the development cluster.
      runtimeTools =
        pkgs: with pkgs; [
          rustc
          gcc
          bubblewrap
          util-linux
          postgresql_17
        ];
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
        in
        rec {
          prio = pkgs.callPackage ./nix/prio.nix { runtimeTools = runtimeTools pkgs; };
          default = prio;
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = pkgsFor system;
        in
        {
          # flake.lock pins every tool; no rustup is needed.
          default = pkgs.mkShell {
            packages =
              (runtimeTools pkgs)
              ++ (with pkgs; [
                cargo
                clippy
                rustfmt
                git
                lua5_4
                nixfmt-rfc-style
                openssl
                pkg-config
              ]);
            # Prio links programs statically, so that a program needs no shared
            # library inside its sandbox. Only `prio build` uses this path; it
            # must not be on the ordinary linker search path.
            PRIO_STATIC_LIBC = "${pkgs.glibc.static}/lib";
            # The data `cargo xtask unicode` derives its table from.
            PRIO_UCD_DIR = "${pkgs.unicode-character-database}/share/unicode";
          };
        }
      );

      formatter = forAllSystems (system: (pkgsFor system).nixfmt-rfc-style);

      checks = forAllSystems (system: {
        prio = self.packages.${system}.prio;
      });
    };
}
