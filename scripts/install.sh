#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
CFG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/holos"
LEGACY_CFG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/xreal-sense"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}"
APP_DIR="${DATA_DIR}/applications"
HOLO_DIR="${DATA_DIR}/holofacts"

# 1. Build and install unified `holos` daemon & CLI (+ backwards-compatible `xreal-sense` symlink)
cargo build --release --manifest-path "$REPO_ROOT/Cargo.toml" -j "${HOLOS_JOBS:-4}"

mkdir -p "$BIN_DIR" "$UNIT_DIR" "$CFG_DIR" "$APP_DIR"
install -m 0755 "$REPO_ROOT/target/release/holos" "$BIN_DIR/holos"
ln -sfn "$BIN_DIR/holos" "$BIN_DIR/xreal-sense"
install -m 0644 "$REPO_ROOT/systemd/holosd.service" "$UNIT_DIR/holosd.service"

# Migrate legacy xreal-sense config/profiles into ~/.config/holos on first install
if [[ ! -f "$CFG_DIR/config.toml" ]]; then
  if [[ -f "$LEGACY_CFG_DIR/config.toml" ]]; then
    cp "$LEGACY_CFG_DIR/config.toml" "$CFG_DIR/config.toml"
    echo "Migrated existing config from $LEGACY_CFG_DIR/config.toml to $CFG_DIR/config.toml"
  else
    install -m 0644 "$REPO_ROOT/config/example.toml" "$CFG_DIR/config.toml"
    echo "Installed default config to $CFG_DIR/config.toml"
  fi
fi
if [[ ! -f "$CFG_DIR/profiles.toml" && -f "$LEGACY_CFG_DIR/profiles.toml" ]]; then
  cp "$LEGACY_CFG_DIR/profiles.toml" "$CFG_DIR/profiles.toml"
  echo "Migrated existing profiles from $LEGACY_CFG_DIR/profiles.toml to $CFG_DIR/profiles.toml"
fi

# 2. Install Holofacts runtime, templates, CLI, and agent skill
if [[ -d "$REPO_ROOT/holofacts" ]]; then
  mkdir -p "$HOLO_DIR/bin" "$HOLO_DIR/lib" "$HOLO_DIR/runtime" "$HOLO_DIR/templates"
  install -m 0755 "$REPO_ROOT/holofacts/bin/holofact-view" "$HOLO_DIR/bin/holofact-view"
  install -m 0644 "$REPO_ROOT/holofacts/lib/"*.mjs "$HOLO_DIR/lib/"
  install -m 0644 "$REPO_ROOT/holofacts/runtime/"*.js "$HOLO_DIR/runtime/"
  install -m 0644 "$REPO_ROOT/holofacts/templates/"*.html "$HOLO_DIR/templates/"
  if [[ -f /usr/share/omarchy/default/games/vibes/three.min.js ]]; then
    ln -sfn /usr/share/omarchy/default/games/vibes/three.min.js "$HOLO_DIR/runtime/three.min.js"
  fi
  ln -sfn "$HOLO_DIR/bin/holofact-view" "$BIN_DIR/holofact-view"
  echo "Installed Holofacts runtime & CLI to $HOLO_DIR and $BIN_DIR/holofact-view"
fi

if [[ -d "$REPO_ROOT/skills/holofact" ]]; then
  skill_dirs=(
    "$HOME/.agents/skills"
    "$HOME/.claude/skills"
    "$HOME/.codex/skills"
    "$HOME/.gemini/config/skills"
  )
  for agy_dir in "$HOME"/.t3/userdata/providers/antigravity/*/config/skills; do
    [[ -d "$agy_dir" ]] && skill_dirs+=("$agy_dir")
  done
  for sdir in "${skill_dirs[@]}"; do
    mkdir -p "$sdir"
    ln -sfn "$REPO_ROOT/skills/holofact" "$sdir/holofact"
  done
  echo "Linked holofact agent skill into ${#skill_dirs[@]} harness directories"
fi

# 3. Build and install Holos Control Panel (Rune UI) + `xreal-panel` compat symlink.
# Keep jobs capped at 2 by default since Rune's larger crates need ~1 GB each.
PANEL_JOBS="${HOLOS_PANEL_JOBS:-${XREAL_PANEL_JOBS:-2}}"
if cargo build --release --manifest-path "$REPO_ROOT/panel/Cargo.toml" -j "$PANEL_JOBS"; then
  install -m 0755 "$REPO_ROOT/panel/target/release/holos-panel" "$BIN_DIR/holos-panel"
  ln -sfn "$BIN_DIR/holos-panel" "$BIN_DIR/xreal-panel"
  if [[ -f "$REPO_ROOT/assets/holos-mark.svg" ]]; then
    mkdir -p "${DATA_DIR}/icons/hicolor/scalable/apps"
    install -m 0644 "$REPO_ROOT/assets/holos-mark.svg" "${DATA_DIR}/icons/hicolor/scalable/apps/holos.svg"
  fi
  install -m 0644 "$REPO_ROOT/panel/holos-panel.desktop" "$APP_DIR/holos-panel.desktop"
  rm -f "$APP_DIR/xreal-panel.desktop"
  echo "Installed Holos Control Panel to $BIN_DIR/holos-panel (compat: xreal-panel)"
else
  echo "Could not build Holos Control Panel; everything else is still installed" >&2
fi

# 4. Build and install GPU 3D Parallax layer (`holos-parallax` + `xreal-parallax` compat symlink)
if command -v cmake >/dev/null 2>&1 && [[ -f "$REPO_ROOT/panel/CMakeLists.txt" ]]; then
  cmake -S "$REPO_ROOT/panel" -B "$REPO_ROOT/panel/build" -DCMAKE_BUILD_TYPE=Release
  cmake --build "$REPO_ROOT/panel/build" -j"${HOLOS_JOBS:-2}"
  if [[ -f "$REPO_ROOT/panel/build/holos-parallax" ]]; then
    install -m 0755 "$REPO_ROOT/panel/build/holos-parallax" "$BIN_DIR/holos-parallax"
    ln -sfn "$BIN_DIR/holos-parallax" "$BIN_DIR/xreal-parallax"
    echo "Installed Holos 3D Parallax layer to $BIN_DIR/holos-parallax (compat: xreal-parallax)"
  fi
fi

# 5. Omarchy bar widget (`ruttydm.holos`) + `holos-display` helper (+ `xreal` compat symlink).
# Linked, not copied, so edits land back in this repo.
if [[ -d "$REPO_ROOT/omarchy/plugins/ruttydm.holos" ]]; then
  PLUGIN_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/omarchy/plugins"
  # Quickshell won't load a plugin folder that resolves outside ~/.config, so keep a real
  # folder and link each file into it.
  [[ -L "$PLUGIN_DIR/ruttydm.holos" ]] && rm "$PLUGIN_DIR/ruttydm.holos"
  mkdir -p "$PLUGIN_DIR/ruttydm.holos"
  for f in "$REPO_ROOT/omarchy/plugins/ruttydm.holos/"*; do
    ln -sfn "$f" "$PLUGIN_DIR/ruttydm.holos/$(basename "$f")"
  done
  ln -sfn "$REPO_ROOT/omarchy/bin/holos-display" "$BIN_DIR/holos-display"
  ln -sfn "$REPO_ROOT/omarchy/bin/holos-display" "$BIN_DIR/xreal"
  echo "Linked ruttydm.holos bar widget and $BIN_DIR/holos-display (compat: xreal)"
fi

# 6. Transition cleanly from legacy `xreal-sense.service` to `holosd.service`
systemctl --user daemon-reload
if systemctl --user is-active --quiet xreal-sense.service || systemctl --user is-enabled --quiet xreal-sense.service 2>/dev/null; then
  systemctl --user disable --now xreal-sense.service 2>/dev/null || true
  echo "Disabled legacy xreal-sense.service in favor of holosd.service"
fi
rm -f "$UNIT_DIR/xreal-sense.service"
systemctl --user enable --now holosd.service
systemctl --user restart holosd.service
systemctl --user --no-pager status holosd.service

# 7. Helpful next-step hints (non-blocking)
if [[ ! -f /etc/udev/rules.d/70-holos-glasses.rules ]]; then
  echo ""
  echo "TIP: For non-root USB HID access to XREAL Air / VITURE / Rokid / RayNeo glasses, run once:"
  echo "  sudo cp \"$REPO_ROOT/udev/70-holos-glasses.rules\" /etc/udev/rules.d/ && sudo udevadm control --reload-rules && sudo udevadm trigger"
fi
if [[ ! -f "${DATA_DIR}/holos/models/palm_detection_mediapipe_2023feb.onnx" ]]; then
  echo "TIP: To enable offline bare-hand gesture tracking (~8 MB MediaPipe ONNX models), run:"
  echo "  holos hands setup"
fi
