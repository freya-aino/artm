{
  description = "artm — a terminal multiplexer that is the agent harness";

  # One input, on purpose. This project's dependency discipline extends to its
  # packaging: a Rust-toolchain overlay would be one more flake to trust and to
  # keep current, and nixpkgs already carries rustc 1.99, which is this
  # workspace's `rust-version`. If that stops being true, the build fails
  # loudly at the MSRV rather than silently somewhere stranger.
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      lib = nixpkgs.lib;
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forEach = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      # The single source of truth for the version is the workspace manifest,
      # which is also what the release workflow tags. Three places that could
      # disagree is two too many.
      version = (lib.importTOML ./Cargo.toml).workspace.package.version;

      # The three programs artm shells out to. All are looked up *by name* on
      # `PATH` -- `artm-shell` runs `bash`, `artm-worktree` runs `git`, and
      # `artm-sandbox` runs `bwrap` (and restores the parent's `PATH` after
      # `env_clear` precisely so that lookup still works). On NixOS there is no
      # `/usr/bin/git`, so wrapping the binaries is not a nicety here: it is
      # the difference between a daemon that can start a run and one that
      # reports `NotFound`.
      runtimeDeps = pkgs: [ pkgs.bashInteractive pkgs.git pkgs.bubblewrap ];

      artm = pkgs: pkgs.rustPlatform.buildRustPackage {
        pname = "artm";
        inherit version;

        # An allow-list, not an exclude-list. `target/` is 7 GB on a working
        # checkout and naming what goes in makes it impossible to copy by
        # accident. `docs/` is here because one test resolves
        # `docs/examples` relative to its manifest.
        src = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./crates ./docs ];
        };
        cargoLock.lockFile = ./Cargo.lock;

        # The build identity both binaries append to their version
        # (`0.1.3+<id>`), which is how a client notices it is driving a daemon
        # from another build. The source above has no `.git`, so the build
        # script cannot ask git; the flake's own revision stands in. Seven
        # digits, as `crates/artm/build.rs` takes from git, so a Nix build and
        # a cargo build of one commit agree. `unknown` is never warned about.
        ARTM_BUILD_ID = self.shortRev or self.dirtyShortRev or "unknown";

        nativeBuildInputs = [ pkgs.makeWrapper ];

        # The three programs a user runs, and not artm-paint: a development
        # tool for rendering screens to pictures, which its own manifest says
        # nobody installs. Naming the packages also keeps it out of the build.
        cargoBuildFlags = [ "-p" "artm" "-p" "artmd" "-p" "artm-agent" ];

        # `cargo test` is NOT run here, and this is the one line in this file
        # worth reading twice. This project's tests put terminals into raw
        # mode, fork children with `pre_exec` and spawn shells; running them
        # naively has twice killed the session that started the run. They are
        # run by `./scripts/test.sh`, which caps memory and detaches stdin.
        # See AGENT.md. A sandboxed Nix build would most likely survive it,
        # but "most likely" is not the standard this tree holds itself to.
        doCheck = false;

        postInstall = ''
          # artm-agent too: started by artmd it inherits the daemon's wrapped
          # PATH, but run by hand (`artm-agent --task ...`) its bash tool
          # would find no bash on NixOS.
          for b in artm artmd artm-agent; do
            wrapProgram $out/bin/$b \
              --prefix PATH : ${lib.makeBinPath (runtimeDeps pkgs)}
          done
        '';

        meta = {
          description = "A terminal multiplexer that is the agent harness";
          homepage = "https://github.com/freya-aino/artm";
          license = with lib.licenses; [ mit asl20 ];
          platforms = lib.platforms.linux;
          # So `nix run github:freya-aino/artm` runs the client rather than
          # guessing between two binaries.
          mainProgram = "artm";
        };
      };
    in
    {
      packages = forEach (pkgs: rec {
        artm = self.lib.artm pkgs;
        default = artm;
      });

      devShells = forEach (pkgs: {
        default = pkgs.mkShell {
          packages = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
            # What the gates in `scripts/` need: python3 for the markdown link
            # checker, and the runtime programs so the ignored real-bash and
            # real-bwrap suites can be run deliberately.
            pkgs.python3
          ] ++ runtimeDeps pkgs;
        };
      });

      # Exposed so the package function can be reused -- by a NixOS module, or
      # by a flake that overrides nixpkgs -- without copying it.
      lib.artm = artm;
    };
}
