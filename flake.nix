{
  description = "nool_module: the Nool hub, HashWeb replicas as a Logos Core module (logos-sdk-rust), syncing over delivery_module v1";

  inputs = {
    # lcn-common 0.1.11, the revision logos-sdk-rust's renderer is built against.
    logos-sdk-common.url = "github:logos-co/logos-sdk-common/e701e580de3b497ed4d1d22a11bc7292c000124c";
    # Keep in step with rust-lib/Cargo.toml's `logos-sdk` rev (tools/generate.sh refuses a mismatch).
    logos-sdk-rust = {
      url = "github:logos-co/logos-sdk-rust/7449ac73b4c14c4e83c4be97685880f6678f7147";
      inputs.logos-sdk-common.follows = "logos-sdk-common";
    };
    nixpkgs.follows = "logos-sdk-rust/nixpkgs";
    # What two of the blockchain node's crates link (rust-lib/chain), which they would download while
    # they build. As the node pins them at the revision in rust-lib/chain/Cargo.toml.
    circuits.url = "github:logos-blockchain/logos-blockchain-circuits/v0.5.7";
    rapidsnark.url = "github:logos-blockchain/logos-blockchain-rust-rapidsnark/e91187f8ccb5bbfc7bb00dac88169112428da78f";
  };

  outputs =
    {
      self,
      nixpkgs,
      logos-sdk-common,
      logos-sdk-rust,
      circuits,
      rapidsnark,
    }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f system nixpkgs.legacyPackages.${system});

      generated = ./rust-lib/src/generated;

      # The crate's sources and nothing else. `./rust-lib` alone copies the whole directory,
      # rust-lib/target (GBs) and result* links included, whenever the flake is read as a plain
      # path (`path:.`, or a copy outside git), where .gitignore does not apply.
      rustSrc = lib.fileset.toSource {
        root = ./rust-lib;
        fileset = lib.fileset.unions [
          ./rust-lib/Cargo.toml
          ./rust-lib/Cargo.lock
          ./rust-lib/src
          ./rust-lib/dictionaries
          ./rust-lib/chain
          ./rust-lib/typeset
          ./rust-lib/mcp
        ];
      };

      # Its crates with nothing in them: what `deps` below is built of.
      emptySrc =
        pkgs:
        pkgs.runCommand "nool-module-empty" { } ''
          mkdir -p $out/src $out/chain/src $out/typeset/src $out/mcp/src
          cp ${./rust-lib/Cargo.toml} $out/Cargo.toml
          cp ${./rust-lib/Cargo.lock} $out/Cargo.lock
          cp ${./rust-lib/chain/Cargo.toml} $out/chain/Cargo.toml
          cp ${./rust-lib/typeset/Cargo.toml} $out/typeset/Cargo.toml
          cp ${./rust-lib/mcp/Cargo.toml} $out/mcp/Cargo.toml
          touch $out/src/lib.rs $out/chain/src/lib.rs $out/typeset/src/lib.rs
          echo 'fn main() {}' | tee $out/typeset/src/main.rs > $out/mcp/src/main.rs
        '';
    in
    {
      packages = forAllSystems (
        system: pkgs:
        let
          built = logos-sdk-rust.lib.mkLogosRustModule {
            inherit system;
            pname = "nool-module";
            version = "0.2.0";
            src = rustSrc;
            moduleName = "nool_module";
            exportsFile =
              generated + (if pkgs.stdenv.hostPlatform.isLinux then "/nool_module.map" else "/nool_module.exports");
            descFile = generated + "/nool_module.lcnbd";
            # `placement: "process"`: the hub holds every joined space and a network worker, and
            # is shared by every view, as delivery and chat are.
            placement = "process";
            cargoLock = {
              lockFile = ./rust-lib/Cargo.lock;
              # The logos-sdk and hashseq git dependencies, fetched at evaluation by their locked rev.
              allowBuiltinFetchGit = true;
            };
            lintSrcDir = ./rust-lib/src;
          };
          # On Linux a module may ask nothing of the C++ library, nor name a symbol nobody has
          # (logos-module-check), and rust-lib/chain's C and C++ do both. So libstdc++ is linked in: a
          # directory with its archive alone comes first. What is weak and stays undefined (hooks to
          # give AWS-LC another allocator, jemalloc's sdallocx, libstdc++'s for transactional memory,
          # the set-up of a thread-local of RocksDB's that needs none)
          # is hidden, which makes the linker settle it as absent.
          absent = pkgs.writeText "absent.s" (
            "  .section .absent,\"\",%progbits\n"
            + lib.concatMapStrings (s: "  .weak ${s}\n  .hidden ${s}\n  .8byte ${s}\n") [
              "OPENSSL_memory_alloc"
              "OPENSSL_memory_free"
              "OPENSSL_memory_get_size"
              "OPENSSL_memory_realloc"
              "sdallocx"
              "_ZGTtnam"
              "_ZGTtdlPv"
              "_ZGTtdlPvm"
              "_ZTHN7rocksdb10perf_levelE"
            ]
            + "  .section .note.GNU-stack,\"\",%progbits\n"
          );
          linuxSetup = ''
            mkdir -p "$TMPDIR/cxx"
            ln -s ${pkgs.stdenv.cc.cc}/lib/libstdc++.a "$TMPDIR/cxx/"
            $CC -c ${absent} -o "$TMPDIR/absent.o"
          '';
          linuxFlags = "-L native=$TMPDIR/cxx -C link-arg=$TMPDIR/absent.o -C link-arg=-Wl,-u,__cxa_pure_virtual ";
          # The helper hands its flags (`-D warnings`, the export list, the linker wrapper) to cargo
          # through RUSTFLAGS, which reaches every crate cargo links: a dependency's build script,
          # and hashseq's own cdylib (it is a wasm crate too), each of which then fails to link
          # against nool_module's export list. `cargo rustc` gives them to this crate alone.
          tools = old: {
            # For the C in rust-lib/chain's dependencies.
            nativeBuildInputs = old.nativeBuildInputs ++ [
              pkgs.cmake
              pkgs.perl
              pkgs.pkg-config
              pkgs.rustPlatform.bindgenHook
            ];
            dontUseCmakeConfigure = true;
            # Nix seeds each derivation's flags with its own name. bindgen goes by them, and with it
            # RocksDB and more, which `deps` would build in vain.
            preBuild = (old.preBuild or "") + ''
              export BINDGEN_EXTRA_CLANG_ARGS="$(sed 's/-frandom-seed=[^ ]*//g' <<< "$BINDGEN_EXTRA_CLANG_ARGS")"
            '';
            LBC_ROOT_DIR = circuits.packages.${system}.default;
            RAPIDSNARK_LIB_DIR = rapidsnark.packages.${system}.rapidsnark;
          };
          from = "cargo build --release --offline --locked ";
          # The program that sets Typst pages (rust-lib/src/typesetter.rs starts it), and the one agents
          # start (rust-lib/src/agents.rs).
          programs = "${from} -p nool-typeset --bin nool-typeset -p nool-mcp --bin nool-mcp";
          # Everything it depends on, built: most of the work, and the same until Cargo.lock changes.
          deps = built.overrideAttrs (old: tools old // {
            pname = "nool-module-deps";
            src = emptySrc pkgs;
            buildPhase = ''
              ${lib.head (lib.splitString "export RUSTFLAGS" old.buildPhase)}
              ${from} --lib
              ${programs}
              runHook postBuild
            '';
            # It names the hub's sources, which would build all of this anew with every change to them.
            checkPhase = "";
            doCheck = false;
            dontFixup = true;
            installPhase = "cp -R target $out";
          });
          module = built.overrideAttrs (old: tools old // {
            buildPhase =
              let
                inherit (pkgs.stdenv.hostPlatform) isLinux;
              in
              assert lib.hasInfix from old.buildPhase;
              ''
                cp -Rp ${deps} target  # with their times, by which cargo tells what is old
                chmod -R u+w target
                rm -rf target/release/build/nool-*  # the empty ones
              ''
              + lib.optionalString isLinux linuxSetup
              + builtins.replaceStrings [ from ] [
                "flags=\"$RUSTFLAGS\"; unset RUSTFLAGS; cargo rustc --lib --release --offline --locked -- $flags ${lib.optionalString isLinux linuxFlags}"
              ] old.buildPhase;
            postBuild = (old.postBuild or "") + ''
              unset RUSTFLAGS
              ${programs}
            '';
            postInstall = (old.postInstall or "") + ''
              install -D -m 0755 -t $out/bin target/release/nool-typeset target/release/nool-mcp
            '';
          });
        in
        {
          default = module;
          nool_module = module;
          # The helper's `conformCheck` wraps its own derivation, not `module`; the same check here.
          conform = pkgs.runCommand "nool-module-conform" { } ''
            mkdir -p $out
            ${lib.getExe' logos-sdk-common.packages.${system}.lcn-conform "lcn-conform"} check \
              ${module}/lib/libnool_module${pkgs.stdenv.hostPlatform.extensions.sharedLibrary} \
              --module:nool_module \
              --desc:${generated + "/nool_module.lcnbd"} \
              | tee $out/report.txt
          '';
        }
      );

      # `nix run .#generate` rewrites rust-lib/src/generated/ from contracts/ with the pinned tools;
      # `nix run .#generate -- --check` fails if it is stale. Run from basecamp/.
      apps = forAllSystems (
        system: pkgs:
        let
          generate = pkgs.writeShellApplication {
            name = "nool-module-generate";
            text = ''
              export LCN_COMMON=${lib.getExe logos-sdk-common.packages.${system}.lcn-common}
              export SDK_GEN=${lib.getExe' logos-sdk-rust.packages.${system}.logos-sdk-gen "logos-sdk-gen"}
              export DESC_TOOLS=${lib.getExe' logos-sdk-rust.packages.${system}.desc-tools "desc_tools"}
              export SDK_REV=${logos-sdk-rust.rev}
              if [ ! -x tools/generate.sh ]; then
                echo "run from basecamp/ (tools/generate.sh not found)" >&2
                exit 1
              fi
              exec tools/generate.sh "$@"
            '';
          };
        in
        {
          generate = {
            type = "app";
            program = lib.getExe generate;
          };
        }
      );
    };
}
