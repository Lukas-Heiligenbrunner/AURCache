//! How a package is built: its platforms, makepkg flags and the settings it
//! may override for itself.

use crate::action::use_action;
use crate::api::client;
use crate::platforms::PlatformChecklist;
use crate::routes::Route;
use crate::screens::package_scope::use_scoped_package;
use crate::widgets::Modal;
use aurcache_client::{
    ExtendedPackage, PackagePatch, PackageSource, Setting, SettingSource, SettingsEntry,
};
use aurcache_common::build_flags::{OFFERED, Offered};
use aurcache_common::settings::LocalNetworkMode;
use aurcache_common::source::SourceHost;
use dioxus::prelude::*;
use std::collections::BTreeSet;
use std::rc::Rc;

#[component]
pub(super) fn BuildConfigCard(pkg: ExtendedPackage, on_changed: EventHandler<()>) -> Element {
    let mut package = use_scoped_package();
    let entry = use_resource(use_reactive(&pkg.name, move |pkgbase| async move {
        client()?
            .settings(Some(&pkgbase))
            .await
            .map_err(|error| error.to_string())
    }));
    // What a package's value would inherit, which the package's own settings
    // do not say once it has one.
    let global = use_resource(|| async {
        client()?
            .settings(None)
            .await
            .map_err(|error| error.to_string())
    });
    let inherited = |which: PackageValue| {
        global
            .read()
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .map(|settings| which.shown(settings).value)
    };
    let saved_for = pkg.name.clone();
    rsx! {
        div { class: "card bg-base-100 shadow-xl",
            div { class: "card-body",
                h2 { class: "card-title text-base", "Build config" }
                PlatformField {
                    pkgbase: pkg.name.clone(),
                    selected: pkg.selected_platforms.clone(),
                    on_changed,
                }
                BuildFlagsField {
                    pkgbase: pkg.name.clone(),
                    // A package with no flags stores an empty string, which the
                    // API splits on `;` into one empty flag rather than none.
                    // Left in, it renders as a chip with no label.
                    flags: pkg
                        .selected_build_flags
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|flag| !flag.trim().is_empty())
                        .collect(),
                    // The chips show the package as it was fetched, and the
                    // fetch a save restarts lands later. Until it does, the
                    // saved list is written into the package already fetched
                    // -- while that is still the package it was saved for --
                    // so the chips show what the server took. `on_changed`
                    // restarts the fetch, which cancels any in flight (a poll
                    // included), so the next package shown was fetched after
                    // the save was stored.
                    on_saved: move |saved: Vec<String>| {
                        if let Some(Ok(pkg)) = &mut *package.write()
                            && pkg.name == saved_for
                        {
                            pkg.selected_build_flags = Some(saved);
                        }
                        on_changed.call(());
                    },
                }
                PersistBuildDirField { key: "persist-{pkg.name}", pkgbase: pkg.name.clone(), entry }
                PackageValueField {
                    key: "artifact-{pkg.name}",
                    pkgbase: pkg.name.clone(),
                    entry,
                    which: PackageValue::ArtifactSize,
                }
                PackageValueField {
                    key: "timeout-{pkg.name}",
                    pkgbase: pkg.name.clone(),
                    entry,
                    which: PackageValue::JobTimeout,
                }
                PackageValueField {
                    key: "ssh-key-{pkg.name}",
                    pkgbase: pkg.name.clone(),
                    entry,
                    which: PackageValue::SshKey,
                }
                PackageValueField {
                    key: "local-network-{pkg.name}",
                    pkgbase: pkg.name.clone(),
                    entry,
                    which: PackageValue::LocalNetwork,
                    inherited: inherited(PackageValue::LocalNetwork),
                    auto_note: auto_local_network(&pkg.package_source, pkg.source_host),
                }
                // Editing the sources is what creates or clears the package's
                // patch, so the button says whether there is one rather than a
                // row of its own saying so beside it.
                Link {
                    class: "btn btn-sm btn-block mt-2",
                    to: Route::PackageSource { pkgbase: pkg.name.clone(), path: vec![] },
                    if pkg.has_patch { "Edit sources (patch exists)" } else { "Edit sources" }
                }
                // The per-package makepkg.conf/pacman.conf overrides. They
                // need a page of their own — two full-height editors — and
                // without a way through it is reachable only by typing its URL.
                Link {
                    class: "btn btn-sm btn-block mt-2",
                    to: Route::PackageConfigFiles { pkgbase: pkg.name },
                    "Config files"
                }
            }
        }
    }
}

/// Whether this package keeps its build tree between builds.
///
/// A boolean with no Save step: toggling applies immediately, which is all the
/// setting warrants. The checkbox flips on click and a re-read after the write
/// keeps the row showing what the server actually holds, and where it now comes
/// from — a package override, or a value inherited from elsewhere.
///
/// Read through the settings sub-resource rather than the package object:
/// settings are fetched separately, and folding one of them into the package
/// payload would make every package request carry it.
#[component]
fn PersistBuildDirField(
    pkgbase: String,
    mut entry: Resource<Result<aurcache_client::ApplicationSettings, String>>,
) -> Element {
    use crate::setting_editor::{
        MutationOutcome, SettingEdit, SettingScope, use_editor_draft, use_setting_mutations,
    };
    let controller = use_setting_mutations();
    let busy = controller.busy;
    let error = move || (controller.status)().and_then(Result::err);
    let loaded = entry
        .read()
        .as_ref()
        .and_then(|result| result.as_ref().ok())
        .map(|settings| settings.persistent_builddir.value.to_string());
    let mut draft = use_editor_draft(loaded);
    let scope = SettingScope::Package(pkgbase);
    let save_scope = scope.clone();
    let set = move |enabled: bool| {
        let scope = save_scope.clone();
        async move {
            let value = enabled.to_string();
            draft.with_mut(|draft| draft.edit(value.clone()));
            if controller
                .apply(
                    &scope,
                    SettingEdit::set(Setting::PersistentBuilddir, value).editing(draft),
                )
                .await
                == MutationOutcome::Applied
            {
                entry.restart();
            }
        }
    };
    let reset = move |_| {
        let scope = scope.clone();
        async move {
            if controller
                .apply(
                    &scope,
                    SettingEdit::reset(Setting::PersistentBuilddir).editing(draft),
                )
                .await
                == MutationOutcome::Applied
            {
                entry.restart();
            }
        }
    };

    rsx! {
        div { class: "flex gap-2 py-1 text-sm items-center",
            span { class: "opacity-60 w-32 shrink-0", "Persist build dir" }
            div { class: "min-w-0 flex-1",
                match &*entry.read_unchecked() {
                    None => rsx! {
                        span { class: "loading loading-spinner loading-xs" }
                    },
                    Some(Err(e)) => rsx! {
                        span { class: "text-xs text-error", "Could not load the setting: {e}" }
                    },
                    Some(Ok(settings)) => {
                        let source = settings.persistent_builddir.source;
                        let locked = source == SettingSource::Env;
                        rsx! {
                            div { class: "flex items-center gap-2 flex-wrap",
                                input {
                                    r#type: "checkbox",
                                    class: "toggle toggle-primary",
                                    disabled: locked || busy(),
                                    checked: draft().text() == "true",
                                    onchange: move |e: FormEvent| {
                                        set(e.checked())
                                    },
                                }
                                if source == SettingSource::Package && !locked && !busy() {
                                    button {
                                        class: "btn btn-ghost btn-xs",
                                        title: "Discard this package's override and inherit the default again",
                                        onclick: reset,
                                        "Reset"
                                    }
                                }
                                if let Some(message) = error() {
                                    span { class: "text-xs text-error", "{message}" }
                                }
                            }
                            if locked
                                && let Some(name) = Setting::PersistentBuilddir.meta().env_name
                            {
                                p { class: "text-xs text-warning", "unset ${name} to allow control here" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A server setting this package may set for itself: the largest file its
/// builds may upload, how long one may run, the SSH key its builds may use,
/// or whether they may reach the local network.
///
/// Each resolves per package (see `Setting::MaxArtifactSize`), so one outsized
/// or slow package can be allowed more without raising the limit for all, and
/// one package can be given a key no other build gets. Shown as it is written
/// (`20G`, `3h`, `default`), with where the value comes from; typing a new one
/// offers Save, picking one of a fixed set saves it, and a package override
/// offers Reset, which inherits the global value again. For the SSH key, a
/// saved empty value is no value: the package uses the global key again.
#[component]
fn PackageValueField(
    pkgbase: String,
    mut entry: Resource<Result<aurcache_client::ApplicationSettings, String>>,
    which: PackageValue,
    /// The value that the package inherits without its own, when known.
    #[props(default)]
    inherited: Option<String>,
    /// What the value `auto` decided for this package, shown while it is
    /// `auto`.
    #[props(default)]
    auto_note: Option<&'static str>,
) -> Element {
    let setting = which.setting();
    use crate::setting_editor::{
        MutationOutcome, SettingEdit, SettingScope, use_editor_draft, use_setting_mutations,
    };
    let controller = use_setting_mutations();
    let busy = controller.busy;
    let error = move || (controller.status)().and_then(Result::err);
    let loaded = entry
        .read()
        .as_ref()
        .and_then(|result| result.as_ref().ok())
        .map(|settings| which.shown(settings));
    // The option that a pick shows until the stored value catches up with it,
    // or until its save fails and the stored one shows again.
    let mut picked = use_signal(|| None::<String>);
    let stored_choice = loaded
        .as_ref()
        .map(|entry| chosen(entry.source, &entry.value).to_owned());
    use_effect(use_reactive(&stored_choice, move |_| picked.set(None)));
    let mut draft = use_editor_draft(loaded.map(|entry| entry.value));
    let scope = SettingScope::Package(pkgbase);
    let save_scope = scope.clone();
    let pick_scope = scope.clone();
    let pick = move |value: String| {
        let scope = pick_scope.clone();
        picked.set(Some(value.clone()));
        spawn(async move {
            match controller.apply(&scope, choice_edit(setting, value)).await {
                MutationOutcome::Applied => entry.restart(),
                MutationOutcome::Failed | MutationOutcome::Busy => picked.set(None),
            }
        });
    };
    let save = move |_| {
        let scope = save_scope.clone();
        async move {
            let value = draft().text().trim().to_owned();
            if controller
                .apply(&scope, SettingEdit::set(setting, value).editing(draft))
                .await
                == MutationOutcome::Applied
            {
                entry.restart();
            }
        }
    };
    let reset = move |_| {
        let scope = scope.clone();
        async move {
            if controller
                .apply(&scope, SettingEdit::reset(setting).editing(draft))
                .await
                == MutationOutcome::Applied
            {
                entry.restart();
            }
        }
    };

    rsx! {
        div { class: "flex gap-2 py-1 text-sm items-center",
            span { class: "opacity-60 w-32 shrink-0", "{which.label()}" }
            div { class: "min-w-0 flex-1",
                match &*entry.read_unchecked() {
                    None => rsx! { span { class: "loading loading-spinner loading-xs" } },
                    Some(Err(e)) => rsx! {
                        span { class: "text-xs text-error", "Could not load the setting: {e}" }
                    },
                    Some(Ok(settings)) => {
                        let SettingsEntry { value: current, source } = which.shown(settings);
                        // No lock for an environment variable: a package's own
                        // value outranks it (Package -> Env -> Global -> Default),
                        // so an override here still applies.
                        let changed = draft().text().trim() != current;
                        let choices = which.choices();
                        let shown = picked().unwrap_or_else(|| chosen(source, &current).to_owned());
                        rsx! {
                            div { class: "flex items-center gap-2 flex-wrap",
                                if let Some(choices) = &choices {
                                    ChoiceSelect {
                                        choices: choices.clone(),
                                        inherited,
                                        shown,
                                        disabled: busy(),
                                        onpick: pick,
                                    }
                                } else {
                                    input {
                                        r#type: "text",
                                        class: "input input-bordered input-xs w-24 font-mono",
                                        placeholder: which.placeholder(),
                                        disabled: busy(),
                                        value: draft().text(),
                                        oninput: move |e| draft.with_mut(|draft| draft.edit(e.value())),
                                    }
                                }
                                span {
                                    class: "badge badge-ghost badge-sm",
                                    title: "Where this value comes from",
                                    match source {
                                        SettingSource::Package => "this package",
                                        SettingSource::Global => "global",
                                        SettingSource::Env => "environment",
                                        SettingSource::Default => "default",
                                    }
                                }
                                if current == "auto"
                                    && let Some(note) = auto_note
                                {
                                    span { class: "text-xs opacity-60", "{note}" }
                                }
                                if changed && choices.is_none() {
                                    button {
                                        class: "btn btn-primary btn-xs",
                                        disabled: busy(),
                                        onclick: save,
                                        "Save"
                                    }
                                }
                                if source == SettingSource::Package && !busy() {
                                    button {
                                        class: "btn btn-ghost btn-xs",
                                        title: "Discard this package's value and use the global one again",
                                        onclick: reset,
                                        "Reset"
                                    }
                                }
                            }
                            if let Some(message) = error() {
                                p { class: "text-xs text-error", "{message}" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The values a package may set for itself, each shown by [`PackageValueField`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PackageValue {
    ArtifactSize,
    JobTimeout,
    SshKey,
    /// `auto`, `on` or `off`.
    LocalNetwork,
}

impl PackageValue {
    const fn setting(self) -> Setting {
        match self {
            Self::ArtifactSize => Setting::MaxArtifactSize,
            Self::JobTimeout => Setting::JobTimeout,
            Self::SshKey => Setting::BuildSshKey,
            Self::LocalNetwork => Setting::BuildLocalNetwork,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::ArtifactSize => "Max artifact size",
            Self::JobTimeout => "Job timeout",
            Self::SshKey => "Build SSH key",
            Self::LocalNetwork => "Local network",
        }
    }

    /// The values to pick from, for a setting that takes one of a fixed set;
    /// `None` for one that is typed.
    fn choices(self) -> Option<Vec<&'static str>> {
        match self {
            Self::ArtifactSize | Self::JobTimeout | Self::SshKey => None,
            Self::LocalNetwork => {
                Some(LocalNetworkMode::ALL.map(LocalNetworkMode::as_str).to_vec())
            }
        }
    }

    const fn placeholder(self) -> &'static str {
        match self {
            Self::ArtifactSize => "20G",
            Self::JobTimeout => "1h",
            Self::SshKey => "default",
            Self::LocalNetwork => "auto",
        }
    }

    /// The value as it is written, and where it comes from.
    fn shown(self, settings: &aurcache_client::ApplicationSettings) -> SettingsEntry<String> {
        match self {
            Self::ArtifactSize => SettingsEntry {
                value: aurcache_common::units::format_size(settings.max_artifact_size.value),
                source: settings.max_artifact_size.source,
            },
            Self::JobTimeout => SettingsEntry {
                value: aurcache_common::units::format_duration(u64::from(
                    settings.job_timeout.value,
                )),
                source: settings.job_timeout.source,
            },
            Self::SshKey => SettingsEntry {
                value: settings.build_ssh_key.value.clone(),
                source: settings.build_ssh_key.source,
            },
            Self::LocalNetwork => SettingsEntry {
                value: settings.build_local_network.value.as_str().to_string(),
                source: settings.build_local_network.source,
            },
        }
    }
}

/// The value of the option that inherits: picking it removes the package's
/// own value. No choice is empty.
const INHERIT: &str = "";

/// The option that a package's stored value selects: its own value, or
/// [`INHERIT`] when it has none.
fn chosen(source: SettingSource, value: &str) -> &str {
    if source == SettingSource::Package {
        value
    } else {
        INHERIT
    }
}

/// What picking the option `value` changes.
fn choice_edit(setting: Setting, value: String) -> crate::setting_editor::SettingEdit {
    use crate::setting_editor::SettingEdit;
    if value == INHERIT {
        SettingEdit::reset(setting)
    } else {
        SettingEdit::set(setting, value)
    }
}

/// A select over `choices`, after an option that inherits `inherited`.
/// `shown` is the option that it selects.
#[component]
fn ChoiceSelect(
    choices: Vec<&'static str>,
    inherited: Option<String>,
    shown: String,
    disabled: bool,
    onpick: EventHandler<String>,
) -> Element {
    let inherit = inherited.map_or_else(
        || "inherit".to_owned(),
        |value| format!("inherit (global: {value})"),
    );
    rsx! {
        select {
            class: "select select-bordered select-xs w-auto font-mono",
            disabled,
            onchange: move |e: FormEvent| onpick.call(e.value()),
            option { value: INHERIT, selected: shown == INHERIT, "{inherit}" }
            for choice in choices {
                option {
                    key: "{choice}",
                    value: choice,
                    selected: shown == choice,
                    "{choice}"
                }
            }
        }
    }
}

/// What `build_local_network` at `auto` decided for a package from `source`,
/// from the `host` that the server recorded. Unknown for a git package until
/// a check resolves its host.
fn auto_local_network(source: &PackageSource, host: Option<SourceHost>) -> &'static str {
    match (source, host) {
        (_, Some(SourceHost::Local)) => "local repository: yes",
        (PackageSource::Git(_), None) => "local repository: unknown",
        (_, Some(SourceHost::Remote) | None) => "local repository: no",
    }
}

/// The platforms a package is built for, with an inline editor.
///
/// Changing this changes which dependencies are required — a PKGBUILD can
/// declare `depends_aarch64` separately — so the server re-resolves the
/// dependency graph on save. That is why the page reloads afterwards rather
/// than patching the field in place.
#[component]
pub fn PlatformField(
    pkgbase: String,
    selected: Vec<String>,
    on_changed: EventHandler<()>,
) -> Element {
    let mut editing = use_signal(|| false);
    let mut draft = use_signal(|| selected.clone());
    let action = use_action();

    // Reset the draft each time the editor opens, so a cancelled edit does not
    // linger into the next one.
    let start = {
        let selected = selected.clone();
        move |_| {
            draft.set(selected.clone());
            action.clear();
            editing.set(true);
        }
    };

    rsx! {
        div { class: "flex gap-2 py-1 text-sm",
            span { class: "opacity-60 w-24 shrink-0", "Platforms" }
            div { class: "min-w-0 flex-1",
                if editing() {
                    div { class: "flex flex-col gap-1",
                        PlatformChecklist {
                            selected: draft(),
                            onchange: move |next| draft.set(next),
                        }
                        if let Some(message) = action.error() {
                            span { class: "text-xs text-error", "{message}" }
                        }
                        div { class: "flex gap-2 pt-1",
                            button {
                                class: "btn btn-primary btn-xs",
                                // A package built for nothing would never build
                                // again, so saving an empty set is refused
                                // rather than accepted and puzzled over later.
                                disabled: action.busy() || draft().is_empty(),
                                onclick: move |_| {
                                    let pkgbase = pkgbase.clone();
                                    async move {
                                        let patch = PackagePatch {
                                            platforms: Some(draft()),
                                            ..Default::default()
                                        };
                                        let saved = action
                                            .run(async {
                                                client()?
                                                    .patch_package(&pkgbase, &patch)
                                                    .await
                                                    .map_err(|e| e.to_string())
                                            })
                                            .await;
                                        if saved.is_some() {
                                            editing.set(false);
                                            on_changed.call(());
                                        }
                                    }
                                },
                                "Save"
                            }
                            button {
                                class: "btn btn-ghost btn-xs",
                                disabled: action.busy(),
                                onclick: move |_| editing.set(false),
                                "Cancel"
                            }
                        }
                    }
                } else {
                    div { class: "flex items-center gap-2 flex-wrap",
                        span { class: "font-mono text-xs", {selected.join(", ")} }
                        button {
                            class: "btn btn-ghost btn-xs",
                            onclick: start,
                            "Change"
                        }
                    }
                }
            }
        }
    }
}

/// The makepkg flags this package builds with, as read-only chips, and the
/// dialog that changes them.
///
/// The server keeps a package's flags in the order of [`OFFERED`], so the
/// chips come in that order as given.
#[component]
fn BuildFlagsField(
    pkgbase: String,
    flags: Vec<String>,
    on_saved: EventHandler<Vec<String>>,
) -> Element {
    // The package the dialog was opened for. This component stays mounted
    // when the route moves between packages, so the dialog shows only while
    // that is still the package on screen: never with one package's draft
    // under another's name.
    let mut editing = use_signal(|| None::<String>);
    // Leaving that package forgets it, so coming back finds the dialog
    // closed, however it was left: a save cut short included. The check
    // below hides the dialog in the same render; this runs after it.
    use_effect(use_reactive(&pkgbase, move |pkgbase: String| {
        if editing
            .peek()
            .as_deref()
            .is_some_and(|opened| opened != pkgbase)
        {
            editing.set(None);
        }
    }));
    let mut edit_button = use_signal(|| None::<Rc<MountedData>>);
    // However the dialog closes, focus goes back to the button that opened it.
    let mut close = move || {
        editing.set(None);
        if let Some(button) = edit_button() {
            spawn(async move {
                let _ = button.set_focus(true).await;
            });
        }
    };
    let open = editing.read().as_deref() == Some(pkgbase.as_str());
    let opening = pkgbase.clone();

    rsx! {
        div { class: "flex gap-2 py-1 text-sm",
            span { class: "opacity-60 w-24 shrink-0", "Flags" }
            div { class: "min-w-0 flex-1 flex flex-wrap items-center gap-1",
                if flags.is_empty() {
                    span { class: "opacity-60 text-xs", "makepkg defaults" }
                } else {
                    for flag in flags.iter() {
                        span { key: "{flag}", class: "badge badge-outline font-mono text-xs", "{flag}" }
                    }
                }
                button {
                    class: "btn btn-ghost btn-xs",
                    aria_label: "Edit build flags",
                    onmounted: move |e: MountedEvent| edit_button.set(Some(e.data())),
                    onclick: move |_| editing.set(Some(opening.clone())),
                    "Edit"
                }
            }
        }
        // Mounted only while open, so every opening starts from the saved
        // flags and a dismissed draft is gone with it.
        if open {
            BuildFlagsDialog {
                pkgbase,
                saved: flags,
                on_close: move |()| close(),
                on_saved: move |saved: Vec<String>| {
                    close();
                    on_saved.call(saved);
                },
            }
        }
    }
}

/// One checkbox per offered flag, over a draft that only a Save sends.
///
/// The endpoint takes the whole list, so Save sends all of it at once.
#[component]
fn BuildFlagsDialog(
    pkgbase: String,
    /// The flags the package has now.
    saved: Vec<String>,
    /// Dismissed without saving.
    on_close: EventHandler<()>,
    /// The server took this list.
    on_saved: EventHandler<Vec<String>>,
) -> Element {
    let mut draft = use_signal(|| Draft::new(&saved));
    // Saved flags that change while the dialog is open, with a refresh say,
    // are taken in by a draft nobody has edited; an edit is kept as it is.
    use_effect(use_reactive(&saved, move |saved: Vec<String>| {
        let fresh = Draft::new(&saved);
        if !draft.peek().edited() && *draft.peek() != fresh {
            draft.set(fresh);
        }
    }));
    let action = use_action();
    let busy = action.busy();
    let changed = draft.read().differs(&saved);

    let save = {
        let pkgbase = pkgbase.clone();
        move |_| {
            let pkgbase = pkgbase.clone();
            async move {
                let flags = draft.read().flags();
                let patch = draft.read().patch();
                let saved = action
                    .run(async {
                        client()?
                            .patch_package(&pkgbase, &patch)
                            .await
                            .map_err(|e| e.to_string())
                    })
                    .await;
                if saved.is_some() {
                    on_saved.call(flags);
                }
            }
        }
    };

    rsx! {
        Modal {
            open: true,
            label: "Build flags for {pkgbase}",
            on_close,
            locked: busy,
            h3 { class: "font-bold text-lg", "Build flags" }
            p { class: "text-sm opacity-70 pt-1 pb-3",
                "Passed to makepkg on every build of {pkgbase}. With none ticked, it builds as makepkg does by default."
            }
            {flag_list(draft, busy)}
            if let Some(message) = action.error() {
                div {
                    class: "alert alert-error text-sm mt-3",
                    role: "alert",
                    tabindex: "-1",
                    // Save is disabled while its request runs, which takes
                    // focus out of the dialog; back inside, Escape closes it
                    // again, and the error is what a screen reader reads next.
                    onmounted: move |e| async move {
                        let _ = e.set_focus(true).await;
                    },
                    span { "{message}" }
                }
            }
            div { class: "modal-action",
                button {
                    class: "btn btn-sm",
                    disabled: busy,
                    onclick: move |_| on_close.call(()),
                    "Cancel"
                }
                button {
                    class: "btn btn-primary btn-sm",
                    disabled: busy || !changed,
                    onclick: save,
                    if busy {
                        span { class: "loading loading-spinner loading-xs" }
                    }
                    "Save"
                }
            }
        }
    }
}

/// A row per offered flag, laid out as the add dialog's search results are:
/// the flag on one line, what it does under it.
fn flag_list(draft: Signal<Draft>, locked: bool) -> Element {
    rsx! {
        ul { class: "menu menu-sm p-0 max-h-[60vh] overflow-y-auto border border-base-300 rounded-box flex-nowrap",
            for (index, offered) in OFFERED.iter().enumerate() {
                li { key: "{offered.flag}", {flag_row(offered, draft, locked, index == 0)} }
            }
        }
    }
}

/// An offered flag's checkbox, inside the label that names the flag and says
/// what it does, so a click anywhere on it toggles the box.
///
/// The `first` box takes focus as it mounts, which puts focus inside the
/// dialog as it opens.
fn flag_row(offered: &Offered, mut draft: Signal<Draft>, locked: bool, first: bool) -> Element {
    let id = checkbox_id(offered.flag);
    let flag = offered.flag;
    let ticked = draft.read().has(flag);
    rsx! {
        label {
            class: if locked { "flex items-start gap-3 cursor-not-allowed" } else { "flex items-start gap-3 cursor-pointer" },
            input {
                r#type: "checkbox",
                class: "checkbox checkbox-sm mt-0.5",
                id: "{id}",
                aria_labelledby: "{id}-flag",
                aria_describedby: "{id}-summary",
                checked: ticked,
                disabled: locked,
                onchange: move |e: FormEvent| draft.with_mut(|draft| draft.set(flag, e.checked())),
                onmounted: move |e: MountedEvent| async move {
                    if first {
                        let _ = e.set_focus(true).await;
                    }
                },
            }
            div { class: "flex flex-col gap-0.5 min-w-0",
                span { id: "{id}-flag", class: "font-mono", "{flag}" }
                span { id: "{id}-summary", class: "text-xs opacity-60", "{offered.summary}" }
            }
        }
    }
}

/// The element id of a flag's checkbox: `--nocheck` is `build-flag-nocheck`.
fn checkbox_id(flag: &str) -> String {
    format!("build-flag-{}", flag.trim_start_matches('-'))
}

/// The flags ticked in [`BuildFlagsDialog`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Draft {
    ticked: BTreeSet<String>,
    /// The list it started from, as it would save it.
    seeded: Vec<String>,
}

impl Draft {
    /// A draft with the saved flags ticked.
    fn new(saved: &[String]) -> Self {
        let mut draft = Self {
            ticked: saved.iter().cloned().collect(),
            seeded: Vec::new(),
        };
        draft.seeded = draft.flags();
        draft
    }

    /// Tick `flag`, or untick it.
    fn set(&mut self, flag: &str, on: bool) {
        if on {
            self.ticked.insert(flag.to_string());
        } else {
            self.ticked.remove(flag);
        }
    }

    /// Whether `flag` is ticked.
    fn has(&self, flag: &str) -> bool {
        self.ticked.contains(flag)
    }

    /// The list to save: the ticked flags in the order of [`OFFERED`], the
    /// order the server keeps them in.
    fn flags(&self) -> Vec<String> {
        OFFERED
            .iter()
            .filter(|offered| self.has(offered.flag))
            .map(|offered| offered.flag.to_string())
            .collect()
    }

    /// The request that saves the draft.
    fn patch(&self) -> PackagePatch {
        PackagePatch {
            build_flags: Some(self.flags()),
            ..Default::default()
        }
    }

    /// Whether saving would store something other than `saved`.
    fn differs(&self, saved: &[String]) -> bool {
        self.flags() != saved
    }

    /// Whether it would save something other than the list it started from.
    fn edited(&self) -> bool {
        self.differs(&self.seeded)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BuildFlagsDialog, BuildFlagsField, ChoiceSelect, Draft, INHERIT, OFFERED,
        auto_local_network, choice_edit, chosen,
    };
    use crate::setting_editor::SettingChange;
    use aurcache_client::{AurPackage, GitSourceSpec, PackageSource, Setting, SettingSource};
    use aurcache_common::source::SourceHost;
    use dioxus::prelude::*;

    fn flags(list: &[&str]) -> Vec<String> {
        list.iter().map(|flag| (*flag).to_string()).collect()
    }

    #[test]
    fn the_list_to_save_follows_offered_order_not_ticking_order() {
        let mut draft = Draft::default();
        draft.set("--skippgpcheck", true);
        draft.set("--holdver", true);
        draft.set("--nocheck", true);
        assert_eq!(
            draft.flags(),
            flags(&["--nocheck", "--holdver", "--skippgpcheck"])
        );
    }

    /// What Save sends is the list in that order too, not the draft's own.
    #[test]
    fn saving_sends_the_flags_in_offered_order() {
        let mut draft = Draft::default();
        draft.set("--holdver", true);
        draft.set("--nocheck", true);
        assert_eq!(
            draft.patch().build_flags,
            Some(flags(&["--nocheck", "--holdver"]))
        );
    }

    #[test]
    fn unticking_takes_a_flag_off_the_list() {
        let mut draft = Draft::new(&flags(&["--nocheck", "--nodeps"]));
        draft.set("--nocheck", false);
        assert_eq!(draft.flags(), flags(&["--nodeps"]));
    }

    /// The server stores only offered flags, so neither does the list to save.
    #[test]
    fn the_list_to_save_holds_only_offered_flags() {
        let draft = Draft::new(&flags(&["--bogus", "--holdver"]));
        assert_eq!(draft.flags(), flags(&["--holdver"]));
    }

    #[test]
    fn a_draft_differs_only_once_it_would_save_something_else() {
        let saved = flags(&["--nocheck"]);
        let mut draft = Draft::new(&saved);
        assert!(!draft.differs(&saved));

        draft.set("--holdver", true);
        assert!(draft.differs(&saved));

        draft.set("--holdver", false);
        assert!(!draft.differs(&saved), "ticked and unticked again");
    }

    /// An empty list is how a package goes back to makepkg's defaults, so
    /// unticking the last flag is a change to send.
    #[test]
    fn unticking_every_flag_is_a_change() {
        let saved = flags(&["--nocheck"]);
        let mut draft = Draft::new(&saved);
        draft.set("--nocheck", false);
        assert!(draft.differs(&saved));
        assert!(draft.flags().is_empty());
    }

    /// An edit is what keeps a draft from following the saved flags, and
    /// undoing it is no edit.
    #[test]
    fn a_draft_is_edited_only_while_it_would_save_something_new() {
        let mut draft = Draft::new(&flags(&["--nocheck"]));
        assert!(!draft.edited());

        draft.set("--holdver", true);
        assert!(draft.edited());

        draft.set("--holdver", false);
        assert!(!draft.edited(), "ticked and unticked again");
    }

    /// A stored flag that is no longer offered is not an edit: the draft has
    /// never held it.
    #[test]
    fn a_fresh_draft_over_an_unoffered_flag_is_not_edited() {
        assert!(!Draft::new(&flags(&["--bogus", "--holdver"])).edited());
    }

    #[component]
    fn Dialog(saved: Vec<String>) -> Element {
        rsx! {
            BuildFlagsDialog {
                pkgbase: "hello",
                saved,
                on_close: move |()| {},
                on_saved: move |_| {},
            }
        }
    }

    #[component]
    fn Field(flags: Vec<String>) -> Element {
        rsx! {
            BuildFlagsField { pkgbase: "hello", flags, on_saved: move |_| {} }
        }
    }

    fn render_dialog(saved: &[&str]) -> String {
        let mut dom = VirtualDom::new_with_props(
            Dialog,
            DialogProps {
                saved: flags(saved),
            },
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    fn render_field(list: &[&str]) -> String {
        let mut dom = VirtualDom::new_with_props(Field, FieldProps { flags: flags(list) });
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    /// The text as it appears in markup, where an apostrophe is escaped.
    fn escaped(text: &str) -> String {
        text.replace('\'', "&#39;")
    }

    #[test]
    fn the_dialog_offers_every_flag_with_what_it_does() {
        let html = render_dialog(&[]);
        for offered in OFFERED {
            assert!(
                html.contains(offered.flag),
                "{} missing:\n{html}",
                offered.flag
            );
            assert!(
                html.contains(&escaped(offered.summary)),
                "the summary of {} missing:\n{html}",
                offered.flag
            );
        }
        assert!(
            html.contains("aria-label=\"Build flags for hello\""),
            "{html}"
        );
    }

    /// The text of the element whose id is `id`, up to its first child.
    fn text_of<'a>(html: &'a str, id: &str) -> Option<&'a str> {
        let (_, rest) = html.split_once(&format!("id=\"{id}\""))?;
        let (_, rest) = rest.split_once('>')?;
        rest.split('<').next()
    }

    /// A box is named by its flag and described by what the flag does, so a
    /// screen reader says both rather than just "checkbox".
    #[test]
    fn each_box_is_named_by_its_flag_and_described_by_its_summary() {
        let html = render_dialog(&[]);
        for offered in OFFERED {
            let id = super::checkbox_id(offered.flag);
            let input = html
                .split("<input")
                .skip(1)
                .find(|input| input.contains(&format!("id=\"{id}\"")))
                .unwrap_or_else(|| panic!("no box for {}:\n{html}", offered.flag));
            let input = input.split('>').next().unwrap_or("");
            assert!(
                input.contains(&format!("aria-labelledby=\"{id}-flag\"")),
                "{input}"
            );
            assert!(
                input.contains(&format!("aria-describedby=\"{id}-summary\"")),
                "{input}"
            );
            assert_eq!(text_of(&html, &format!("{id}-flag")), Some(offered.flag));
            assert_eq!(
                text_of(&html, &format!("{id}-summary")),
                Some(escaped(offered.summary).as_str())
            );
        }
    }

    #[test]
    fn the_dialog_starts_with_the_saved_flags_ticked() {
        let html = render_dialog(&["--holdver"]);
        let ticked: Vec<&str> = html
            .split("<input")
            .skip(1)
            .filter(|input| input.split('>').next().unwrap_or("").contains("checked"))
            .collect();
        assert_eq!(ticked.len(), 1, "{html}");
        assert!(ticked[0].contains("id=\"build-flag-holdver\""), "{html}");
    }

    /// Nothing has changed yet, so there is nothing to save.
    #[test]
    fn save_waits_for_a_change() {
        let html = render_dialog(&["--holdver"]);
        let save = html
            .split("<button")
            .find(|button| button.contains("Save"))
            .expect("a Save button");
        assert!(
            save.split('>').next().unwrap_or("").contains("disabled"),
            "{html}"
        );
    }

    #[test]
    fn the_summary_shows_the_set_flags_as_chips() {
        let html = render_field(&["--nocheck", "--holdver"]);
        assert!(html.contains(">--nocheck</span>"), "{html}");
        assert!(html.contains(">--holdver</span>"), "{html}");
        assert!(!html.contains("makepkg defaults"), "{html}");
        // The dialog is not mounted until Edit is clicked.
        assert!(!html.contains("--nodeps"), "{html}");
    }

    #[test]
    fn the_summary_names_the_defaults_when_no_flag_is_set() {
        let html = render_field(&[]);
        assert!(html.contains("makepkg defaults"), "{html}");
        assert!(html.contains(">Edit</button>"), "{html}");
    }

    /// Only a package's own value selects a value: without one, the option
    /// that inherits shows, so that picking the inherited value saves it.
    #[test]
    fn a_package_without_its_own_value_shows_inherit() {
        assert_eq!(chosen(SettingSource::Package, "off"), "off");
        for source in [
            SettingSource::Global,
            SettingSource::Env,
            SettingSource::Default,
        ] {
            assert_eq!(chosen(source, "off"), INHERIT, "{source:?}");
        }
    }

    #[test]
    fn picking_inherit_removes_the_value_and_any_other_sets_it() {
        let setting = Setting::BuildLocalNetwork;
        assert!(matches!(
            choice_edit(setting, INHERIT.to_owned()).change,
            SettingChange::Reset
        ));
        assert!(matches!(
            choice_edit(setting, "off".to_owned()).change,
            SettingChange::Set(value) if value == "off"
        ));
    }

    #[component]
    fn Choices(shown: String, inherited: Option<String>) -> Element {
        rsx! {
            ChoiceSelect {
                choices: vec!["auto", "on", "off"],
                inherited,
                shown,
                disabled: false,
                onpick: move |_| {},
            }
        }
    }

    fn render_choices(shown: &str, inherited: Option<&str>) -> String {
        let mut dom = VirtualDom::new_with_props(
            Choices,
            ChoicesProps {
                shown: shown.to_owned(),
                inherited: inherited.map(str::to_owned),
            },
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    /// One option of a rendered select.
    #[derive(Debug, PartialEq, Eq)]
    struct Choice {
        label: String,
        is_selected: bool,
    }

    fn choice(label: &str, is_selected: bool) -> Choice {
        Choice {
            label: label.to_owned(),
            is_selected,
        }
    }

    /// The options of `html`, in order.
    fn options(html: &str) -> Vec<Choice> {
        html.split("<option")
            .skip(1)
            .map(|option| {
                let label = option
                    .split_once('>')
                    .and_then(|(_, rest)| rest.split_once("</option>"))
                    .map_or_else(String::new, |(label, _)| label.to_owned());
                let tag = option.split_once('>').map_or(option, |(tag, _)| tag);
                Choice {
                    label,
                    is_selected: tag.contains("selected=true"),
                }
            })
            .collect()
    }

    #[test]
    fn the_first_option_inherits_and_names_the_inherited_value() {
        let html = render_choices(INHERIT, Some("off"));
        assert_eq!(
            options(&html),
            [
                choice("inherit (global: off)", true),
                choice("auto", false),
                choice("on", false),
                choice("off", false),
            ],
            "{html}"
        );
        let html = render_choices("off", None);
        assert_eq!(
            options(&html),
            [
                choice("inherit", false),
                choice("auto", false),
                choice("on", false),
                choice("off", true),
            ],
            "{html}"
        );
    }

    #[test]
    fn auto_says_what_it_decided_and_when_it_does_not_know() {
        let git = PackageSource::Git(GitSourceSpec {
            url: "https://gitea.lan/me/hello.git".to_owned(),
            r#ref: "main".to_owned(),
            subfolder: String::new(),
        });
        let aur = PackageSource::Aur(AurPackage {
            name: "hello".to_owned(),
            aur_flagged_outdated: false,
            aur_url: "https://aur.archlinux.org/packages/hello".to_owned(),
        });
        for (source, host, expected) in [
            (&git, Some(SourceHost::Local), "local repository: yes"),
            (&git, Some(SourceHost::Remote), "local repository: no"),
            (&git, None, "local repository: unknown"),
            (&aur, None, "local repository: no"),
        ] {
            assert_eq!(auto_local_network(source, host), expected, "{host:?}");
        }
    }
}
