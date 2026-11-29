{
  lib,
  stdenv,
  fetchurl,
  autoPatchelfHook,
  makeWrapper,
  fontconfig,
  wayland,
  libxkbcommon,
  libX11,
  libXcursor,
  libXrandr,
  libXi,
  libGL,
  vulkan-loader,
}:

stdenv.mkDerivation rec {
  pname = "favnyr";
  version = "0.3.8";

  # One release, one architecture. A second architecture cannot be another entry
  # in the flake's system list: each one has its own archive and its own hash, so
  # the url and the hash would both have to be selected from a per-system table
  # here, and `meta.platforms` widened to match.
  src = fetchurl {
    url = "https://github.com/GlitchAwakened/Favnyr/releases/download/v${version}/favnyr-linux-x86_64.tar.gz";
    hash = "sha256-nom0so8vv1um98+YyiMu4eQzONvrWy5QtDRuW4aXCo0=";
  };

  nativeBuildInputs = [
    autoPatchelfHook
    makeWrapper
  ];

  buildInputs = [
    stdenv.cc.cc.lib
    fontconfig
    wayland
    libxkbcommon
    libX11
    libXcursor
    libXrandr
    libXi
    libGL
    vulkan-loader
  ];

  sourceRoot = ".";

  installPhase = ''
    runHook preInstall

    install -Dm755 favnyr $out/bin/favnyr
    install -Dm644 favnyr.svg $out/share/icons/hicolor/scalable/apps/favnyr.svg
    install -Dm644 favnyr.desktop $out/share/applications/favnyr.desktop

    # Older release archives carry no AppStream metadata; without it the
    # application stays invisible to graphical software centres.
    metainfo=io.github.glitchawakened.Favnyr.metainfo.xml
    if [ -f $metainfo ]; then
      install -Dm644 $metainfo $out/share/metainfo/$metainfo
    fi

    # Older release archives contain no backend. Only register the portal when
    # both declarations travel with the binary, keeping the pinned release valid.
    if [ -f favnyr.portal ] && [ -f org.freedesktop.impl.portal.desktop.favnyr.service ]; then
      install -Dm644 favnyr.portal $out/share/xdg-desktop-portal/portals/favnyr.portal
      install -Dm644 org.freedesktop.impl.portal.desktop.favnyr.service \
        $out/share/dbus-1/services/org.freedesktop.impl.portal.desktop.favnyr.service
      substituteInPlace $out/share/dbus-1/services/org.freedesktop.impl.portal.desktop.favnyr.service \
        --replace-fail /usr/bin/favnyr $out/bin/favnyr
    fi

    runHook postInstall
  '';

  postFixup = ''
    wrapProgram $out/bin/favnyr \
      --prefix LD_LIBRARY_PATH : ${
        lib.makeLibraryPath [
          wayland
          libxkbcommon
          libGL
          vulkan-loader
          libX11
          libXcursor
          libXrandr
          libXi
          fontconfig
        ]
      }
  '';

  meta = with lib; {
    description = "Modern and lightweight file manager";
    # The same text the Debian package and the AppStream metadata carry, so
    # the application describes itself the same way wherever it is read.
    longDescription = ''
      Favnyr is a lightweight file browser. At its core are workspaces:
      separate environments that keep their own views, tabs, folders, layouts,
      and display settings. You could have one workspace for work, another for
      games, and another for learning a new subject, then switch between them
      in just two clicks. Favorites remain shared and persistent across all
      workspaces.

      Each workspace can contain multiple split views and movable tabs. Tabs
      can be dragged between views, detached, or dropped onto another view to
      create a new split layout.

      Favnyr also includes shortcuts, local and network drives, configurable
      keyboard shortcuts, and custom commands.

      It can also replace the system's file picker if desired (disabled by
      default).
    '';
    homepage = "https://github.com/GlitchAwakened/Favnyr";
    license = licenses.gpl3Plus;
    # The recipe unpacks a published binary, it does not build from source.
    sourceProvenance = with sourceTypes; [ binaryNativeCode ];
    mainProgram = "favnyr";
    platforms = [ "x86_64-linux" ];
  };
}
