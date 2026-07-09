{
  description = "hashweb_module — HashWeb hub replica as a Logos Basecamp module";

  inputs = {
    logos-module-builder.url = "github:logos-co/logos-module-builder";

    # Pinned to the v0.1.3 release tag (zerokit/RLN nix build fix), in lockstep
    # with logos-chat-module's and logos-chat-ui's pin.
    logos-delivery-module.url = "github:logos-co/logos-delivery-module/v0.1.3";
  };

  outputs = inputs@{ self, logos-module-builder, logos-delivery-module, ... }:
    let
      nixpkgs = logos-module-builder.inputs.nixpkgs;
      systems = [ "aarch64-darwin" "x86_64-darwin" "aarch64-linux" "x86_64-linux" ];
      forAllSystems = fn: nixpkgs.lib.genAttrs systems fn;

      # The builder runs logos-lidl-gen to emit the module-impl scaffold at
      # rust-lib/generated/, compiles the staticlib, and stages it — all driven
      # by metadata.json#codegen.rust. No build.rs, no per-flake buildRustPackage.
      module = system:
        logos-module-builder.lib.mkLogosModule {
          src = ./.;
          configFile = ./metadata.json;
          flakeInputs = {
            delivery_module = logos-delivery-module;
          } // inputs;
        };
    in
    {
      packages = forAllSystems (system:
        let m = (module system).packages.${system};
        in m // {
          hashweb_module = m.default;

          # The matching delivery_module .lgx, re-exported from this flake's
          # locked delivery input, so the exact rev hashweb_module is built
          # against can be installed alongside it.
          "delivery_module-lgx" = logos-delivery-module.packages.${system}.lgx;
        });

      # `nix run .#generate` materialises the two gitignored inputs `rust-lib/`
      # references into the working tree, both from the rev the builder pins:
      # the provider scaffold (logos-lidl-gen over hashweb_module.lidl) at
      # rust-lib/generated/, and the SDK source the crate path-deps as
      # `../logos-rust-sdk-src`. After it, bare `cargo build/test/clippy` works
      # in rust-lib/ directly. Run it from basecamp/.
      apps = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
          lidlGen = logos-module-builder.inputs.logos-rust-sdk.packages.${system}.lidl-gen;
          sdkSrc = logos-module-builder.packages.${system}.rust-sdk-src;
          generate = pkgs.writeShellApplication {
            name = "hashweb-module-generate";
            runtimeInputs = [ lidlGen ];
            text = ''
              root="$PWD"
              if [ ! -f "$root/rust-lib/hashweb_module.lidl" ]; then
                echo "run from basecamp/ (rust-lib/hashweb_module.lidl not found)" >&2
                exit 1
              fi
              echo "generating rust-lib/generated/provider_gen.rs ..."
              mkdir -p "$root/rust-lib/generated"
              logos-lidl-gen "$root/rust-lib/hashweb_module.lidl" --provider \
                --dep delivery_module="$root/rust-lib/deps/delivery_module.lidl" \
                -o "$root/rust-lib/generated/provider_gen.rs"
              echo "staging the SDK source at logos-rust-sdk-src/ ..."
              rm -rf "''${root:?}/logos-rust-sdk-src"
              cp -RL "${sdkSrc}" "$root/logos-rust-sdk-src"
              chmod -R u+w "$root/logos-rust-sdk-src"
              echo "done. bare 'cargo build' now works in rust-lib/"
            '';
          };
        in {
          generate = {
            type = "app";
            program = "${generate}/bin/hashweb-module-generate";
          };
        });
    };
}
