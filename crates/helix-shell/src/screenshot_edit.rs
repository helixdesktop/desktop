//! The screenshot notification's "Edit with …" button
//! (`org.helixdesktop.shell screenshot-edit-command`, helixdesktop/spec
//! `contracts/gsettings/org.helixdesktop.shell.md`), and its "Annotate"
//! button and the overlay's "Annotate Before Saving", which open Helix's
//! annotator (helixdesktop/apps#218).

use std::path::Path;

use gio::prelude::*;

const SHELL: &str = "org.helixdesktop.shell";
const KEY: &str = "screenshot-edit-command";

/// The configured editor: its name for the button and its command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    pub name: String,
    pub command: String,
}

/// The editor set in the settings, if any.
pub fn configured() -> Option<Editor> {
    let command = helix_settings::Schema::open(SHELL).get_or::<String>(KEY, String::new());
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    let program = gio::glib::shell_parse_argv(command).ok()?.first()?.to_string_lossy().into_owned();
    Some(Editor { name: app_name(&program).unwrap_or_else(|| program_name(&program)), command: command.to_owned() })
}

/// The program's file name ("gimp" for "/usr/bin/gimp").
fn program_name(program: &str) -> String {
    Path::new(program).file_name().map_or_else(|| program.to_owned(), |n| n.to_string_lossy().into_owned())
}

/// The name of an installed app whose command runs `program` ("GIMP").
fn app_name(program: &str) -> Option<String> {
    let wanted = program_name(program);
    gio::AppInfo::all().into_iter().filter(|a| a.should_show()).find_map(|app| {
        let exe = app.executable();
        let exe = exe.file_name()?.to_string_lossy();
        (exe == wanted.as_str()).then(|| app.name().to_string())
    })
}

/// `arg` quoted for a command line when it needs it, with `%` doubled
/// (a desktop entry's `Exec`, as GLib reads it, takes `%` for a field code).
fn quote(arg: &str) -> String {
    let plain = !arg.is_empty() && arg.chars().all(|c| c.is_ascii_alphanumeric() || "_-./=:,+@%".contains(c));
    let quoted = if plain { arg.to_owned() } else { format!("'{}'", arg.replace('\'', "'\\''")) };
    quoted.replace('%', "%%")
}

/// `command` with `path` put in: in place of the first of `%f`, `%F`,
/// `%u` or `%U` (other field codes dropped), else after it; quoted for
/// [`gio::AppInfo::create_from_commandline`].
pub fn command_line(command: &str, path: &Path) -> Option<String> {
    let argv = gio::glib::shell_parse_argv(command).ok()?;
    let quoted = quote(&path.to_string_lossy());
    let mut placed = false;
    let mut out = Vec::new();
    for arg in argv {
        let arg = arg.to_string_lossy().into_owned();
        match arg.as_str() {
            "%f" | "%F" | "%u" | "%U" if !placed => {
                out.push(quoted.clone());
                placed = true;
            }
            "%f" | "%F" | "%u" | "%U" | "%i" | "%c" | "%k" => {}
            _ => out.push(quote(&arg)),
        }
    }
    if !placed {
        out.push(quoted);
    }
    Some(out.join(" "))
}

/// The annotator's desktop file (Helix Screenshot's, `helix-screenshot
/// --annotate FILE`).
pub const ANNOTATOR: &str = "org.helixdesktop.Screenshot.Annotator.desktop";

/// The annotator, when it is installed.
pub fn annotator() -> Option<gio::AppInfo> {
    gio::AppInfo::all().into_iter().find(|app| app.id().is_some_and(|id| id == ANNOTATOR))
}

/// Open `path` in the annotator.
pub fn annotate(path: &Path) {
    let Some(app) = annotator() else {
        tracing::warn!("the annotator is not installed");
        return;
    };
    if let Err(err) = app.launch(&[gio::File::for_path(path)], Some(&crate::app_scope::context(None))) {
        tracing::warn!(%err, "cannot open the annotator");
    }
}

/// Run the configured editor on `path`.
pub fn open(path: &Path) {
    let Some(editor) = configured() else { return };
    let Some(line) = command_line(&editor.command, path) else {
        tracing::warn!(command = editor.command, "cannot read the screenshot edit command");
        return;
    };
    // Field codes are filled in above: none left for GLib to add.
    let launched = gio::AppInfo::create_from_commandline(&line, Some(&editor.name), gio::AppInfoCreateFlags::SUPPORTS_STARTUP_NOTIFICATION)
        .and_then(|app| app.launch(&[], Some(&crate::app_scope::context(None))));
    if let Err(err) = launched {
        tracing::warn!(%err, command = editor.command, "cannot open the screenshot editor");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_goes_in() {
        let path = Path::new("/home/u/Pictures/Screenshots/Screenshot From 2026.png");
        assert_eq!(command_line("gimp", path).unwrap(), "gimp '/home/u/Pictures/Screenshots/Screenshot From 2026.png'");
        assert_eq!(command_line("satty --filename %f --early-exit", path).unwrap(), "satty --filename '/home/u/Pictures/Screenshots/Screenshot From 2026.png' --early-exit");
        assert_eq!(command_line("krita %U %i", Path::new("/tmp/a.png")).unwrap(), "krita /tmp/a.png");
        assert_eq!(command_line("my-editor --title \"50% off\"", Path::new("/tmp/it's.png")).unwrap(), "my-editor --title '50%% off' '/tmp/it'\\''s.png'");
        assert_eq!(program_name("/usr/bin/gimp-2.10"), "gimp-2.10");
        assert!(command_line("unbalanced 'quote", path).is_none());
    }
}
