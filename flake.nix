{
  description = "Tunnel development environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { nixpkgs, rust-overlay, ... }:
    let
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-darwin"
        "x86_64-linux"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );
    in
    {
      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          # tunnel-pipewire (Linux sound card): libpipewire, and libclang
          # for the bindgen of pipewire-sys and libspa-sys.
          nativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            pkgs.pkg-config
            pkgs.rustPlatform.bindgenHook
          ];
          buildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.pipewire ];
          packages = [
            (pkgs.rust-bin.stable."1.95.0".default.override {
              extensions = [
                "clippy"
                "rustfmt"
                "rust-src"
              ];
              # Build checks only; board drivers and hardware qualification are separate.
              targets = [
                "thumbv7em-none-eabihf"
                "armv7a-none-eabi"
                "armv7-unknown-linux-gnueabihf"
              ];
            })
          ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            pkgs.wireplumber
            pkgs.python3
            pkgs.iproute2
            pkgs.util-linux
            pkgs.dbus
          ];
        };
      });
    };
}
