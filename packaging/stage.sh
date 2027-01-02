#!/bin/sh
# Lay out an installed Helix under DESTDIR, as packages and the release
# tarball ship it.
#
#   packaging/stage.sh DESTDIR [debian|redhat|arch]
#
# Binaries come from $BIN_DIR (default target/release). The PAM service
# file differs by distribution family (default debian). Translations are
# compiled with msgfmt (GNU gettext); packaging/nfpm-locales.sh lists
# them for nfpm.
set -eu

dest=${1:?usage: packaging/stage.sh DESTDIR [debian|redhat|arch]}
pam=${2:-debian}
bin=${BIN_DIR:-target/release}
root=$(cd "$(dirname "$0")/.." && pwd)

case $pam in
    debian) pam_file=$root/session/pam.d/helix ;;
    redhat|arch) pam_file=$root/packaging/pam.d/helix-redhat ;;
    *) echo "unknown PAM variant: $pam" >&2; exit 2 ;;
esac

# Install polkit policy $1 as $2, its descriptions and messages translated
# into every language of po/LINGUAS (tools/i18n/its says which elements).
policy() {
    install -d "$(dirname "$2")"
    GETTEXTDATADIRS="$root/tools/i18n" msgfmt --xml --template="$1" -d "$root/po" -o "$2"
    chmod 644 "$2"
}

for b in helix-comp helix-shell helix-session helix-portals helix-bluetooth-sendto helix-extensions helix-agent helixctl; do
    install -Dm755 "$bin/$b" "$dest/usr/bin/$b"
done
# helix-agent's man page and shell completions (data/completions is made by
# `helix-agent completions SHELL`; a test keeps it current). zsh's goes to
# Debian's vendor directory here; nfpm.yaml places it per distribution.
install -d "$dest/usr/share/man/man1"
gzip -9n -c "$root/data/man/helix-agent.1" > "$dest/usr/share/man/man1/helix-agent.1.gz"
chmod 644 "$dest/usr/share/man/man1/helix-agent.1.gz"
gzip -9n -c "$root/data/man/helixctl.1" > "$dest/usr/share/man/man1/helixctl.1.gz"
chmod 644 "$dest/usr/share/man/man1/helixctl.1.gz"
install -Dm644 "$root/data/completions/helix-agent.bash" "$dest/usr/share/bash-completion/completions/helix-agent"
install -Dm644 "$root/data/completions/_helix-agent" "$dest/usr/share/zsh/vendor-completions/_helix-agent"
install -Dm644 "$root/data/completions/helix-agent.fish" "$dest/usr/share/fish/vendor_completions.d/helix-agent.fish"
# The extension sandbox's launcher and its AppArmor profile.
install -Dm755 "$bin/helix-extension-sandbox" "$dest/usr/libexec/helix/helix-extension-sandbox"
install -Dm644 "$root/packaging/apparmor/helix-extension-sandbox" "$dest/etc/apparmor.d/helix-extension-sandbox"
# The login screen's monitor layout: the helper pkexec runs, and its polkit
# action (org.helixdesktop.login-screen-monitors).
install -Dm755 "$bin/helix-login-monitors" "$dest/usr/libexec/helix/helix-login-monitors"
policy "$root/data/org.helixdesktop.login-screen-monitors.policy" "$dest/usr/share/polkit-1/actions/org.helixdesktop.login-screen-monitors.policy"
# Helix's mark as the org.helixdesktop.Helix icon.
install -Dm644 "$root/data/icons/hicolor/scalable/apps/org.helixdesktop.Helix.svg" "$dest/usr/share/icons/hicolor/scalable/apps/org.helixdesktop.Helix.svg"
# The session's name and comment in every language of po/LINGUAS
# (Name[de]=…), for login screens.
install -d "$dest/usr/share/wayland-sessions"
msgfmt --desktop --template="$root/session/helix.desktop" -d "$root/po" \
    -o "$dest/usr/share/wayland-sessions/helix.desktop"
chmod 644 "$dest/usr/share/wayland-sessions/helix.desktop"
# Translations (TRANSLATING.md): one catalogue, helix-desktop, for the
# shell, portals, session and greeter.
for lang in $(sed 's/#.*//' "$root/po/LINGUAS"); do
    install -d "$dest/usr/share/locale/$lang/LC_MESSAGES"
    msgfmt --check -o "$dest/usr/share/locale/$lang/LC_MESSAGES/helix-desktop.mo" "$root/po/$lang.po"
done
install -Dm644 "$root/session/helix.portal" "$dest/usr/share/xdg-desktop-portal/portals/helix.portal"
install -Dm644 "$root/session/helix-portals.conf" "$dest/usr/share/xdg-desktop-portal/helix-portals.conf"
install -Dm644 "$root/session/helix-session.toml" "$dest/etc/xdg/helix/session.toml"
install -Dm644 "$root/session/helix-session.target" "$dest/usr/lib/systemd/user/helix-session.target"
# systemd-oomd spares the session bus and other units the session needs.
grep -v '^#' "$root/session/systemd/oomd-avoid.units" | while read -r unit; do
    [ -n "$unit" ] || continue
    install -Dm644 "$root/session/systemd/helix-oomd-avoid.conf" \
        "$dest/usr/lib/systemd/user/$unit.d/50-helix-oomd-avoid.conf"
done
install -Dm644 "$pam_file" "$dest/etc/pam.d/helix"
for schema in "$root"/data/*.gschema.xml; do
    install -Dm644 "$schema" "$dest/usr/share/glib-2.0/schemas/$(basename "$schema")"
done
# The greeter (packaged separately as helix-greeter).
install -Dm755 "$bin/helix-greeter" "$dest/usr/bin/helix-greeter"
install -Dm755 "$root/greeter/helix-greeter-session" "$dest/usr/libexec/helix/helix-greeter-session"
# Changing the login screen's configuration: the helper pkexec runs, and
# its polkit action (org.helixdesktop.login-screen-config).
install -Dm755 "$bin/helix-login-config" "$dest/usr/libexec/helix/helix-login-config"
policy "$root/data/org.helixdesktop.login-screen-config.policy" "$dest/usr/share/polkit-1/actions/org.helixdesktop.login-screen-config.policy"
install -Dm644 "$root/greeter/greetd-helix-greeter.toml" "$dest/etc/greetd/helix-greeter.toml"
install -Dm644 "$root/greeter/greetd.service-helix-greeter.conf" "$dest/usr/lib/systemd/system/greetd.service.d/helix-greeter.conf"
install -Dm644 "$root/greeter/README" "$dest/usr/share/doc/helix-greeter/README"
install -Dm644 "$root/greeter/greeter.toml.example" "$dest/usr/share/doc/helix-greeter/greeter.toml.example"
for f in UNLICENSE LICENSE-0BSD LICENSE-APACHE COPYING; do
    install -Dm644 "$root/$f" "$dest/usr/share/licenses/helix-desktop/$f"
done
install -Dm644 "$root/README.md" "$dest/usr/share/doc/helix-desktop/README.md"
