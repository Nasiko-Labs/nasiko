#!/bin/sh
# Installed as /usr/local/sbin/opencode, ahead of the real binary on PATH.
#
# Each time OpenCode starts it installs @opencode-ai/plugin from npm into its global config folder,
# and a tool step waits until that install ends: about two minutes in a sandbox, longer where the
# egress allowlist leaves npm out. The image carries the package, installed at the pinned
# OpenCode's version in /opt/opencode-plugin. This points the session's config folder at it, so
# OpenCode finds the package installed and skips the install, then runs OpenCode itself. A file
# already in the folder is left as it is.
src=/opt/opencode-plugin
config="${XDG_CONFIG_HOME:-${HOME:-}/.config}/opencode"
if mkdir -p "$config" 2>/dev/null; then
    if [ ! -e "$config/node_modules" ] && [ ! -L "$config/node_modules" ]; then
        ln -s "$src/node_modules" "$config/node_modules" 2>/dev/null
    fi
    for file in package.json package-lock.json; do
        [ -e "$config/$file" ] || cp "$src/$file" "$config/$file" 2>/dev/null
    done
fi
exec /usr/local/bin/opencode "$@"
