# Quire — development shell.
#
# This flake imports the shared devshells from ~/dotfiles/devshells so the
# same toolchain pinning convention is used across projects.  Enter with:
#
#   nix develop
#
# or automatically via direnv (.envrc):
#
#   use flake
#
# ── Inputs ──────────────────────────────────────────────────────────────────

{
  description = "Quire — Rust eReader firmware for the Xteink X4";

  inputs = {
    # Pinned Nixpkgs (authoritative — devshells follow this pin).
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-24.11";

    # Rust toolchain overlay — pins rustc/cargo/rust-analyzer/clippy etc.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    # Shared base devshell templates (Rust, C, Python, Node, …).
    # This project uses the Rust template; ESP32-C3 cross targets are noted
    # below and will be activated in Prompt 7 (x4-quire).
    devshells = {
      url = "path:/home/mark/dotfiles/devshells";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.rust-overlay.follows = "rust-overlay";
    };
  };

  # ── Outputs ──────────────────────────────────────────────────────────────

  outputs =
    { self, nixpkgs, rust-overlay, devshells, ... }:
    let
      system = "x86_64-linux";
    in
    {

      # ── Development shell ────────────────────────────────────────────────
      #
      # Host Rust toolchain (riscv32 cross target is kept optional until the
      # x4-quire firmware crate is un-commented in Cargo.toml).
      #
      # To add the ESP32-C3 cross toolchain later:
      #
      #   targets = [ "riscv32imc-unknown-none-elf" ];
      #
      # and add espflash / probe-rs / esp-hal dependencies via extraPackages
      # or a separate devshell for the firmware crate.

      devShells.${system}.default =
        devshells.lib.${system}.mkRust {
          # Keep in sync with the default in ~/dotfiles/devshells/lib/default.nix
          # or omit to inherit it (currently 1.99.1).
          # rustVersion = "1.99.1";

          # ESP32-C3 (x4-quire firmware) cross target.
          targets = [ "riscv32imc-unknown-none-elf" ];

          extensions = [
            "rust-src"          # stdlib source for rust-analyzer navigation
            "rust-analyzer"     # language server
            "rustfmt"           # code formatter
            "clippy"            # linter (rust-overlay extension name)
          ];

          extraPackages = [
            # Build essentials that Cargo expects at build time.
            nixpkgs.legacyPackages.${system}.gcc
            nixpkgs.legacyPackages.${system}.pkg-config
            nixpkgs.legacyPackages.${system}.openssl
            nixpkgs.legacyPackages.${system}.gnumake
            # Flash + serial monitor for the ESP32-C3 (used by the cargo runner).
            nixpkgs.legacyPackages.${system}.espflash
            # mkfs.fat / fsck.fat for the progress_fat tests.
            nixpkgs.legacyPackages.${system}.dosfstools
          ];

          shellHook = ''
            echo "quire devshell loaded — host + riscv32imc-unknown-none-elf, espflash" >&2
          '';
        };

    };
}