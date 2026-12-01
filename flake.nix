{
  description = "pando Git worktree manager";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { nixpkgs, ... }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-linux"
      ];
      forEachSystem = nixpkgs.lib.genAttrs systems;
    in
    {
      packages = forEachSystem (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
          project = pkgs.rustPlatform.buildRustPackage {
            pname = "pando";
            version = "0.3.0"; # x-release-please-version
            src = ./.;
            nativeBuildInputs = [
              pkgs.gitMinimal
              pkgs.which
              pkgs.zsh
            ]
            ++ pkgs.lib.optional pkgs.stdenv.hostPlatform.isLinux pkgs.procps
            ++ pkgs.lib.optional pkgs.stdenv.hostPlatform.isDarwin pkgs.unixtools.ps;
            preCheck = ''
              export HOME="$TMPDIR/home"
              export LANG=C.UTF-8
              export LC_ALL=C.UTF-8
              mkdir -p "$HOME"
            '';
            cargoLock.lockFile = ./Cargo.lock;
            postInstall = ''
              ln -s pando "$out/bin/pd"
            '';

            meta = {
              description = "Inspect and switch between Git worktrees";
              homepage = "https://github.com/wyattjoh/pando";
              license = pkgs.lib.licenses.mit;
              mainProgram = "pando";
            };
          };
        in
        {
          inherit project;
          default = project;
        }
      );
    };
}
