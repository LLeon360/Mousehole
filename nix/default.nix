{
  stdenv,
  rustPlatform,
  lib,
  pkg-config,
  libX11,
  gtk4,
  libadwaita,
  libXtst,
  wrapGAppsHook4,
  librsvg,
  libgit2,
  glib,
}:
let
  cargoToml = fromTOML (builtins.readFile ../Cargo.toml);
  pname = cargoToml.package.name;
  version = cargoToml.workspace.package.version;
in
rustPlatform.buildRustPackage {
  inherit pname;
  inherit version;

  nativeBuildInputs = [
    pkg-config
    wrapGAppsHook4
  ];

  buildInputs = [
    glib
    gtk4
    libadwaita
    librsvg
    libgit2
  ]
  ++ lib.optionals stdenv.hostPlatform.isLinux [
    libX11
    libXtst
  ];

  src = builtins.path {
    name = pname;
    path = lib.cleanSource ../.;
  };

  cargoLock.lockFile = ../Cargo.lock;

  postInstall = ''
    install -Dm444 *.desktop -t $out/share/applications
    install -Dm444 mousehole-gtk/resources/*.svg -t $out/share/icons/hicolor/scalable/apps
  '';

  meta = with lib; {
    description = cargoToml.package.description;
    homepage = cargoToml.workspace.package.repository;
    license = licenses.gpl3Plus;
    mainProgram = pname;
    platforms = platforms.all;
  };
}
