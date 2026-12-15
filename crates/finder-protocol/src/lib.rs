//! Wire contract between the main app and the Finder Sync app extension.
//!
//! The extension is sandboxed and short-lived; all it needs is the menu tree plus enough
//! context to decide which items apply. Every message carries the host bundle id and the main
//! app's launch instance, so messages from another channel (dev vs release) or from an earlier
//! app process are discarded instead of acting on a stale menu.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Bumped whenever a wire shape changes incompatibly. Both sides refuse a message from another
/// protocol version.
///
/// v3 added the multi-selection targets, the two "many paths / many digests" actions and the
/// `ClickRefused` message. v4 adds the monitored-directory set (optional fields on `State` and
/// `Sync`) and an instance on the quit. The app still answers a v2 or v3 extension (see
/// `app_peer_protocol`): the appex is replaced with the bundle, but the process Finder started
/// before the update keeps running and would otherwise sit on a model it can no longer decode,
/// leaving an empty menu until Finder restarts it. A v2 peer therefore receives today's two
/// single-selection items until it is replaced, and a v3 peer is answered without the roots — it
/// keeps monitoring the boot volume, exactly as it did before the update.
pub const PROTOCOL_VERSION: u32 = 4;

/// The first protocol that understands the monitored-directory set. A peer below it is answered
/// with its own shapes and never sent roots: it monitors the boot volume, as it did before.
pub const ROOTS_PROTOCOL: u32 = 4;

/// The protocol versions the app can answer. Everything else is dropped before parsing, exactly as
/// before: this is a compatibility window for the one appex process an update leaves behind, not a
/// general promise to speak older dialects.
pub const MIN_APP_PROTOCOL: u32 = 2;

/// The version to use when answering a peer that announced `announced`. `None` means the peer is
/// outside the window and no message is sent. Pure, so the window is asserted instead of inferred.
pub fn app_peer_protocol(announced: u32) -> Option<u32> {
    (MIN_APP_PROTOCOL..=PROTOCOL_VERSION)
        .contains(&announced)
        .then_some(announced)
}

/// Cap on a single notification payload. Menu models are small; anything larger is a bug or a
/// spoof attempt and is rejected before parsing.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// Where a menu item is meaningful, as reported by Finder's menu kind and the selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Context {
    /// An item (or several) is selected.
    Items,
    /// The folder background is clicked.
    Container,
    /// A sidebar entry is clicked.
    Sidebar,
}

/// Which selection a menu item needs before it is shown.
///
/// Visibility only: the app re-validates every click against the live selection and the file type
/// before it reads anything, because a distributed notification can be posted by any process and
/// the extension's view of the selection is a moment old.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuTarget {
    /// Applies to whatever the other rules already allow.
    #[default]
    Any,
    /// Shown only when exactly one item is selected, whatever it is. Used by "Copy Path": the path
    /// of a folder is as useful as the path of a file.
    Single,
    /// Shown only when two or more items are selected. Used by the four multi-selection items;
    /// whether any of the selected items can be hashed is decided at click time, not here.
    Multiple,
    /// Shown only when exactly one regular file is selected. A folder, a special file (a FIFO,
    /// a device), more than one item, or a selection the extension could not inspect all hide it.
    SingleRegularFile,
}

/// What the extension could see of the selection when it built the menu.
///
/// `regular_file` is only meaningful for a single item: the extension stats at most one, because
/// every `SingleRegularFile` item is hidden for any other count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// How many items the selection holds. Zero means nothing is selected.
    pub count: usize,
    /// That one item is a regular file. False when it is not, when it could not be inspected, or
    /// when more than one item is selected.
    pub regular_file: bool,
}

impl Selection {
    pub const NONE: Self = Self {
        count: 0,
        regular_file: false,
    };
}

/// How the text of several paths is laid out on the clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathLayout {
    /// One path per line.
    Newline,
    /// One line, each path shell-quoted where it needs to be.
    SingleLine,
}

/// What clicking a leaf does.
///
/// The singular and plural variants are separate on purpose: a menu item promised a shape, and the
/// app re-checks the click against it. `CopyPath`/`CopySha256` are also what a v2 extension still
/// sends from a menu built before the update, so they stay executable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MenuAction {
    NewFile {
        extension: String,
    },
    OpenTerminal {
        bundle_id: String,
    },
    /// One path, exactly as clicking it copied before.
    CopyPath,
    /// Two or more paths.
    CopyPaths {
        layout: PathLayout,
    },
    /// One digest.
    CopySha256,
    /// Two or more digests; `with_name` adds `digest  path` lines instead of bare digests.
    CopySha256Many {
        with_name: bool,
    },
}

/// The selection shape an action promised when its item was built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromisedSelection {
    /// No shape: the action works on whatever it is given (new file, open terminal).
    Any,
    /// Exactly one path.
    One,
    /// Two or more paths.
    Many,
}

impl MenuAction {
    /// The selection shape this action promises, for the app's click-time re-validation. A menu can
    /// stay open while the selection changes, and a distributed notification can name any action,
    /// so the action's own promise is what the click must still satisfy.
    pub fn promised_selection(&self) -> PromisedSelection {
        match self {
            Self::CopyPath | Self::CopySha256 => PromisedSelection::One,
            Self::CopyPaths { .. } | Self::CopySha256Many { .. } => PromisedSelection::Many,
            Self::NewFile { .. } | Self::OpenTerminal { .. } => PromisedSelection::Any,
        }
    }
}

/// One rendered menu element. The app builds the tree; the extension only walks it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MenuNode {
    Item {
        title: String,
        symbol: Option<String>,
        action: MenuAction,
        contexts: Vec<Context>,
        /// A selection requirement on top of `contexts`. Defaulted so a model built before this
        /// field existed still decodes as `Any`.
        #[serde(default)]
        targets: MenuTarget,
    },
    Submenu {
        title: String,
        symbol: Option<String>,
        /// `None` means "always visible": used by the single outer submenu of the submenu layout.
        contexts: Option<Vec<Context>>,
        children: Vec<MenuNode>,
    },
    Separator,
}

impl MenuNode {
    pub fn item(
        title: impl Into<String>,
        symbol: Option<&str>,
        action: MenuAction,
        contexts: &[Context],
    ) -> Self {
        Self::item_targeting(title, symbol, action, contexts, MenuTarget::Any)
    }

    /// An item that additionally requires a particular selection shape.
    pub fn item_targeting(
        title: impl Into<String>,
        symbol: Option<&str>,
        action: MenuAction,
        contexts: &[Context],
        targets: MenuTarget,
    ) -> Self {
        Self::Item {
            title: title.into(),
            symbol: symbol.map(str::to_string),
            action,
            contexts: contexts.to_vec(),
            targets,
        }
    }

    pub fn submenu(
        title: impl Into<String>,
        symbol: Option<&str>,
        contexts: Option<&[Context]>,
        children: Vec<MenuNode>,
    ) -> Self {
        Self::Submenu {
            title: title.into(),
            symbol: symbol.map(str::to_string),
            contexts: contexts.map(|contexts| contexts.to_vec()),
            children,
        }
    }

    /// Whether this node applies in a context.
    pub fn applies(&self, context: Context) -> bool {
        match self {
            Self::Item { contexts, .. } => contexts.contains(&context),
            Self::Submenu { contexts, .. } => contexts
                .as_ref()
                .is_none_or(|contexts| contexts.contains(&context)),
            Self::Separator => true,
        }
    }

    /// Whether the item's selection requirement holds.
    pub fn target_applies(&self, selection: Selection) -> bool {
        match self {
            Self::Item { targets, .. } => match targets {
                MenuTarget::Any => true,
                MenuTarget::Single => selection.count == 1,
                MenuTarget::Multiple => selection.count >= 2,
                MenuTarget::SingleRegularFile => selection.count == 1 && selection.regular_file,
            },
            _ => true,
        }
    }
}

/// Keep only the nodes that apply in `context`, dropping submenus that end up empty and
/// separators (the builder emits none; a hand-made model must not leave a dangling line).
///
/// Pure, so the extension's rendering rules are asserted without a Finder: the app's model, the
/// context and the result are the whole input.
pub fn filter_model(model: &MenuModel, context: Context, selection: Selection) -> MenuModel {
    let mut filtered = model.clone();
    filtered.items = filter_nodes(&model.items, context, selection);
    filtered
}

fn filter_nodes(nodes: &[MenuNode], context: Context, selection: Selection) -> Vec<MenuNode> {
    let mut filtered = Vec::new();
    for node in nodes {
        match node {
            MenuNode::Separator => {}
            MenuNode::Item { .. } => {
                if node.applies(context) && node.target_applies(selection) {
                    filtered.push(node.clone());
                }
            }
            MenuNode::Submenu {
                title,
                symbol,
                contexts,
                children,
            } => {
                if contexts
                    .as_ref()
                    .is_some_and(|contexts| !contexts.contains(&context))
                {
                    continue;
                }
                let children = filter_nodes(children, context, selection);
                if !children.is_empty() {
                    filtered.push(MenuNode::Submenu {
                        title: title.clone(),
                        symbol: symbol.clone(),
                        contexts: contexts.clone(),
                        children,
                    });
                }
            }
        }
    }
    filtered
}

/// The whole menu the extension renders, plus the identity of who produced it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MenuModel {
    pub protocol_version: u32,
    pub model_version: u64,
    pub host_bundle_id: String,
    pub host_instance: String,
    pub items: Vec<MenuNode>,
}

impl MenuModel {
    pub fn empty(host_bundle_id: &str, host_instance: &str, model_version: u64) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            model_version,
            host_bundle_id: host_bundle_id.to_string(),
            host_instance: host_instance.to_string(),
            items: Vec::new(),
        }
    }
}

/// What a menu item carries: the action to run and the surface that asked, so the click path can
/// resolve the right selection without a second lookup at menu-build time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClickTemplate {
    pub action: MenuAction,
    pub trigger: Trigger,
    /// The app instance whose model produced the item the user clicked. A click from a menu built
    /// by an earlier app process must not act against the current one, so the value travels with
    /// the item instead of being read at click time.
    pub host_instance: String,
    pub model_version: u64,
}

/// Which Finder surface opened the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Items,
    Container,
    Sidebar,
    Toolbar,
}

impl Trigger {
    pub fn context(self) -> Context {
        match self {
            Self::Container => Context::Container,
            Self::Sidebar => Context::Sidebar,
            Self::Items | Self::Toolbar => Context::Items,
        }
    }
}

/// Why the extension could not send the click it was asked to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClickRefusal {
    /// The encoded click is larger than `MAX_MESSAGE_BYTES`. It is refused rather than truncated:
    /// copying a subset of the selection would look like a success.
    TooLarge,
    /// The selection had items, but at least one of them could not be turned into a path, so the
    /// click would have named fewer items than the user selected.
    IncompletePaths,
}

/// Extension -> app.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExtToApp {
    /// Liveness + "which model do you have"; the app answers with `State`.
    Sync {
        protocol_version: u32,
        host_bundle_id: String,
        host_instance: String,
        model_version: u64,
        /// The version of the root set the extension has installed, when it has one.
        ///
        /// Sent with every heartbeat and only a few bytes wide: the app compares it with the
        /// version it published to decide whether the paths need resending, which is what keeps
        /// the paths themselves off the wire once the set matches.
        #[serde(default)]
        applied_roots_version: Option<u64>,
        /// How many paths beyond `"/"` the applied set has. A few bytes that ride every heartbeat,
        /// so a local revert to the boot volume (0) is visible even when the full report was lost
        /// or was reported by another extension instance.
        #[serde(default)]
        applied_roots_volumes: usize,
        /// The directories the extension has actually installed, reported only when they changed
        /// since the previous report. The app cannot read Finder's controller, so this is the only
        /// window onto what the extension believes; it also makes the applied set a fact an
        /// automated scenario can assert instead of inferring it from Finder's menu.
        ///
        /// Absent from a v3 message (and ignored by an older app), so it is an observation, never
        /// a command: nothing in the app's behaviour depends on it arriving.
        #[serde(default)]
        applied_roots: Option<RootSet>,
    },
    Click {
        protocol_version: u32,
        host_bundle_id: String,
        host_instance: String,
        model_version: u64,
        request_id: String,
        action: MenuAction,
        /// The selected items, or the folder for a background click. Paths are absolute.
        paths: Vec<String>,
        trigger: Trigger,
    },
    /// A click the extension could not deliver. It carries the same identity as a click, so the
    /// app can drop one from an earlier process, and only says why: it never names paths.
    ClickRefused {
        protocol_version: u32,
        host_bundle_id: String,
        host_instance: String,
        action: MenuAction,
        /// How many items were selected when the click was attempted.
        count: usize,
        reason: ClickRefusal,
    },
}

/// A versioned set of directories the extension monitors.
///
/// The version is the app's counter, not the extension's: the app stamps every published set and
/// the extension echoes the one it applied. A message that arrives late (a mount, a switch flip and
/// the next periodic sync can cross on the wire) carries an older version and must not undo a newer
/// set, which is what the counter is for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootSet {
    pub version: u64,
    /// Absolute paths, `/` first. `["/"]` is the extension's own fallback: the boot volume only.
    pub paths: Vec<String>,
}

/// App -> extension.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppToExt {
    State {
        protocol_version: u32,
        host_bundle_id: String,
        host_instance: String,
        /// Present only when the app's model is newer than the extension's.
        model: Option<MenuModel>,
        /// The directories to monitor, when the app has a set the extension may not have. `None`
        /// means "nothing new" — not "fall back to the boot volume" — so an older app that never
        /// sends this field leaves the extension's current set alone.
        #[serde(default)]
        roots: Option<RootSet>,
    },
    Ack {
        request_id: String,
    },
    /// Orderly quit. The instance is the app launch that is going away; an extension that predates
    /// the field ignores it and still quits (a frozen v3 decoder accepts the extra key, measured).
    Quit {
        #[serde(default)]
        host_instance: Option<String>,
    },
}

/// Serialize a message, refusing anything above the size cap.
pub fn encode<T: Serialize>(message: &T) -> Option<String> {
    let encoded = serde_json::to_string(message).ok()?;
    (encoded.len() <= MAX_MESSAGE_BYTES).then_some(encoded)
}

/// Parse a message from one of our own channels.
pub fn decode<T: DeserializeOwned>(json: &str) -> Option<T> {
    if json.len() > MAX_MESSAGE_BYTES {
        return None;
    }
    serde_json::from_str(json).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The "Copy SHA-256" item is offered only for one regular file. Every other selection shape
    /// must hide it, because the app reads whatever the menu names and a folder, a FIFO or a
    /// multi-item selection has no single digest to copy. (Several files are the *other* item.)
    #[test]
    fn a_single_regular_file_item_needs_exactly_that_selection() {
        let item = MenuNode::item_targeting(
            "Copy SHA-256",
            None,
            MenuAction::CopySha256,
            &[Context::Items],
            MenuTarget::SingleRegularFile,
        );
        let cases = [
            (
                Selection {
                    count: 1,
                    regular_file: true,
                },
                true,
                "one regular file",
            ),
            (
                Selection {
                    count: 1,
                    regular_file: false,
                },
                false,
                "one folder or special file",
            ),
            (
                Selection {
                    count: 2,
                    regular_file: false,
                },
                false,
                "several items",
            ),
            (Selection::NONE, false, "no selection"),
        ];
        for (selection, visible, what) in cases {
            assert_eq!(
                item.target_applies(selection),
                visible,
                "{what} must {} show the item",
                if visible { "" } else { "not" }
            );
        }
    }

    /// The single and multiple items are mutually exclusive: exactly one of them is offered for any
    /// selection, so the menu never shows both "Copy Path" and "Copy Paths".
    #[test]
    fn single_and_multiple_targets_are_mutually_exclusive() {
        let single = MenuNode::item_targeting(
            "Copy Path",
            None,
            MenuAction::CopyPath,
            &[Context::Items],
            MenuTarget::Single,
        );
        let many = MenuNode::item_targeting(
            "Copy Paths",
            None,
            MenuAction::CopyPaths {
                layout: PathLayout::Newline,
            },
            &[Context::Items],
            MenuTarget::Multiple,
        );
        for count in 0..4 {
            let selection = Selection {
                count,
                regular_file: count == 1,
            };
            assert_eq!(
                single.target_applies(selection),
                count == 1,
                "a single target with {count} items"
            );
            assert_eq!(
                many.target_applies(selection),
                count >= 2,
                "a multiple target with {count} items"
            );
        }
    }

    /// The action's own promise is what the app checks the click against, so it must not be
    /// inferred from the item's target: the app never sees the target.
    #[test]
    fn each_copy_action_promises_the_selection_it_was_built_for() {
        let cases = [
            (MenuAction::CopyPath, PromisedSelection::One),
            (MenuAction::CopySha256, PromisedSelection::One),
            (
                MenuAction::CopyPaths {
                    layout: PathLayout::SingleLine,
                },
                PromisedSelection::Many,
            ),
            (
                MenuAction::CopySha256Many { with_name: true },
                PromisedSelection::Many,
            ),
            (
                MenuAction::NewFile {
                    extension: "md".into(),
                },
                PromisedSelection::Any,
            ),
            (
                MenuAction::OpenTerminal {
                    bundle_id: "com.apple.Terminal".into(),
                },
                PromisedSelection::Any,
            ),
        ];
        for (action, promised) in cases {
            assert_eq!(action.promised_selection(), promised, "{action:?}");
        }
    }

    /// A plain item is unaffected by the selection: the new field must not change anything that
    /// was already in the menu.
    #[test]
    fn an_any_target_item_ignores_the_selection() {
        let item = MenuNode::item("Copy Path", None, MenuAction::CopyPath, &[Context::Items]);
        for selection in [
            Selection::NONE,
            Selection {
                count: 1,
                regular_file: true,
            },
            Selection {
                count: 3,
                regular_file: false,
            },
        ] {
            assert!(item.target_applies(selection));
        }
    }

    /// Filtering drops the item AND the submenu that held only it, so no dangling container is
    /// left in the menu.
    #[test]
    fn filtering_removes_an_emptied_submenu() {
        let model = MenuModel {
            protocol_version: PROTOCOL_VERSION,
            model_version: 1,
            host_bundle_id: "test".into(),
            host_instance: "1".into(),
            items: vec![MenuNode::submenu(
                "Oh-My-Tab",
                None,
                None,
                vec![MenuNode::item_targeting(
                    "Copy SHA-256",
                    None,
                    MenuAction::CopySha256,
                    &[Context::Items],
                    MenuTarget::SingleRegularFile,
                )],
            )],
        };
        let folder = Selection {
            count: 1,
            regular_file: false,
        };
        assert!(filter_model(&model, Context::Items, folder)
            .items
            .is_empty());
        let file = Selection {
            count: 1,
            regular_file: true,
        };
        assert_eq!(filter_model(&model, Context::Items, file).items.len(), 1);
    }

    /// An update replaces the appex with the bundle but not the appex process Finder already
    /// started. That process announces v2, and it must still receive a model it can decode (the
    /// two single items) instead of an empty menu; anything outside the window is dropped.
    #[test]
    fn the_app_answers_only_the_protocols_it_speaks() {
        assert_eq!(app_peer_protocol(2), Some(2));
        assert_eq!(app_peer_protocol(PROTOCOL_VERSION), Some(PROTOCOL_VERSION));
        assert_eq!(app_peer_protocol(1), None);
        assert_eq!(app_peer_protocol(PROTOCOL_VERSION + 1), None);
    }

    /// A v2 model must not contain a shape v2 never learned: these are the exact wire spellings the
    /// old decoder maps to its own enum, so a typo here would empty the menu instead of failing a
    /// build.
    #[test]
    fn the_v2_shapes_still_decode_as_v2_knows_them() {
        let json = r#"{"kind":"item","title":"Copy Path","symbol":null,"action":{"type":"copy_path"},"contexts":["items"],"targets":"any"}"#;
        let node: MenuNode = serde_json::from_str(json).expect("a v2 item decodes");
        assert!(node.target_applies(Selection::NONE));
        let json = r#"{"kind":"item","title":"Copy SHA-256","symbol":null,"action":{"type":"copy_sha256"},"contexts":["items"],"targets":"single_regular_file"}"#;
        let node: MenuNode = serde_json::from_str(json).expect("a v2 item decodes");
        assert!(!node.target_applies(Selection::NONE));
    }

    /// A model written before `targets` existed decodes as `Any`, so an older build's model is
    /// still renderable rather than rejected.
    #[test]
    fn a_model_without_targets_decodes_as_any() {
        let json = r#"{"kind":"item","title":"Copy Path","symbol":null,"action":{"type":"copy_path"},"contexts":["items"]}"#;
        let node: MenuNode = serde_json::from_str(json).expect("legacy model decodes");
        assert!(node.target_applies(Selection::NONE));
    }

    fn model() -> MenuModel {
        MenuModel {
            protocol_version: PROTOCOL_VERSION,
            model_version: 7,
            host_bundle_id: "com.example.app".into(),
            host_instance: "instance".into(),
            items: vec![
                MenuNode::submenu(
                    "New File",
                    Some("doc.badge.plus"),
                    None,
                    vec![MenuNode::item(
                        "Markdown",
                        Some("doc.text"),
                        MenuAction::NewFile {
                            extension: "md".into(),
                        },
                        &[Context::Items, Context::Container],
                    )],
                ),
                MenuNode::item(
                    "Open in Ghostty",
                    Some("terminal"),
                    MenuAction::OpenTerminal {
                        bundle_id: "com.mitchellh.ghostty".into(),
                    },
                    &[Context::Container],
                ),
                MenuNode::Separator,
            ],
        }
    }

    #[test]
    fn click_template_round_trips() {
        let template = ClickTemplate {
            action: MenuAction::NewFile {
                extension: "md".into(),
            },
            trigger: Trigger::Container,
            host_instance: "instance".into(),
            model_version: 3,
        };
        assert_eq!(
            decode::<ClickTemplate>(&encode(&template).unwrap()).unwrap(),
            template
        );
    }

    #[test]
    fn menu_model_round_trips() {
        let encoded = encode(&model()).expect("encode");
        let decoded: MenuModel = decode(&encoded).expect("decode");
        assert_eq!(decoded, model());
    }

    #[test]
    fn click_round_trips() {
        let click = ExtToApp::Click {
            protocol_version: PROTOCOL_VERSION,
            host_bundle_id: "com.example.app".into(),
            host_instance: "instance".into(),
            model_version: 3,
            request_id: "request".into(),
            action: MenuAction::CopyPath,
            paths: vec!["/tmp/example".into()],
            trigger: Trigger::Items,
        };
        let decoded: ExtToApp = decode(&encode(&click).expect("encode")).expect("decode");
        assert_eq!(decoded, click);
    }

    /// The refusal is what the user sees instead of a click that silently vanished, and it travels
    /// through the same identity checks as a click.
    #[test]
    fn a_refused_click_round_trips() {
        let refused = ExtToApp::ClickRefused {
            protocol_version: PROTOCOL_VERSION,
            host_bundle_id: "com.example.app".into(),
            host_instance: "instance".into(),
            action: MenuAction::CopyPaths {
                layout: PathLayout::Newline,
            },
            count: 1200,
            reason: ClickRefusal::TooLarge,
        };
        let decoded: ExtToApp = decode(&encode(&refused).expect("encode")).expect("decode");
        assert_eq!(decoded, refused);
    }

    /// The cap is on the whole encoded message, and it is a hard edge: a message whose JSON is
    /// exactly at the cap is sent, one byte more is refused rather than truncated.
    #[test]
    fn oversized_messages_are_refused() {
        // serde_json adds the two quotes around a string, so this encodes to exactly the cap.
        let at_limit = "x".repeat(MAX_MESSAGE_BYTES - 2);
        let encoded = encode(&at_limit).expect("exactly at the cap is still a message");
        assert_eq!(encoded.len(), MAX_MESSAGE_BYTES);
        assert!(decode::<String>(&encoded).is_some());
        let one_byte_over = "x".repeat(MAX_MESSAGE_BYTES - 1);
        assert!(encode(&one_byte_over).is_none());
        let big = "x".repeat(MAX_MESSAGE_BYTES + 1);
        assert!(encode(&big).is_none());
    }

    #[test]
    fn garbage_is_refused() {
        assert!(decode::<AppToExt>("{").is_none());
        assert!(decode::<AppToExt>("{\"type\":\"unknown\"}").is_none());
    }

    #[test]
    fn filtering_drops_items_for_other_contexts_and_empty_submenus() {
        let model = MenuModel {
            protocol_version: PROTOCOL_VERSION,
            model_version: 1,
            host_bundle_id: "com.example.app".into(),
            host_instance: "instance".into(),
            items: vec![
                MenuNode::submenu(
                    "New File",
                    Some("doc.badge.plus"),
                    None,
                    vec![MenuNode::item(
                        "Markdown",
                        None,
                        MenuAction::NewFile {
                            extension: "md".into(),
                        },
                        &[Context::Container],
                    )],
                ),
                MenuNode::item("Copy Path", None, MenuAction::CopyPath, &[Context::Items]),
                MenuNode::Separator,
            ],
        };
        let container = filter_model(&model, Context::Container, Selection::NONE);
        assert_eq!(
            container.items.len(),
            1,
            "only the new-file submenu applies"
        );
        let items = filter_model(&model, Context::Items, Selection::NONE);
        assert_eq!(items.items.len(), 1, "the submenu loses its only child");
        assert!(matches!(items.items[0], MenuNode::Item { .. }));
        let sidebar = filter_model(&model, Context::Sidebar, Selection::NONE);
        assert!(
            sidebar.items.is_empty(),
            "nothing applies to a sidebar click"
        );
    }

    #[test]
    fn filtering_an_empty_model_stays_empty() {
        let model = MenuModel::empty("com.example.app", "instance", 4);
        for context in [Context::Items, Context::Container, Context::Sidebar] {
            assert!(filter_model(&model, context, Selection::NONE)
                .items
                .is_empty());
        }
    }

    #[test]
    fn contexts_filter_items() {
        let node = MenuNode::item("x", None, MenuAction::CopyPath, &[Context::Items]);
        assert!(node.applies(Context::Items));
        assert!(!node.applies(Context::Container));
        assert!(matches!(
            MenuNode::submenu("s", None, None, vec![]),
            MenuNode::Submenu { .. }
        ));
    }

    /// The message a v3 app still sends before this change: no `roots` field at all. It must keep
    /// decoding, and it must decode as "nothing to say about the roots" rather than as an empty
    /// list that the extension would install over its current set.
    #[test]
    fn a_state_message_without_roots_still_decodes() {
        let json = r#"{"type":"state","protocol_version":3,"host_bundle_id":"com.example.app",
            "host_instance":"123-456","model":null}"#;
        let message: AppToExt = decode(json).expect("the v3 shape still decodes");
        match message {
            AppToExt::State { roots, model, .. } => {
                assert!(roots.is_none(), "a missing field is not an instruction");
                assert!(model.is_none());
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// A set the app published, with its version: the extension must be able to tell this apart
    /// from "no news" so an older mount/switch message cannot undo a newer set.
    #[test]
    fn the_roots_round_trip_with_their_version() {
        let roots = RootSet {
            version: 7,
            paths: vec!["/".into(), "/Volumes/vm".into()],
        };
        let message = AppToExt::State {
            protocol_version: PROTOCOL_VERSION,
            host_bundle_id: "com.example.app".into(),
            host_instance: "123-456".into(),
            model: None,
            roots: Some(roots.clone()),
        };
        let encoded = encode(&message).expect("small enough");
        let decoded: AppToExt = decode(&encoded).expect("decodes");
        match decoded {
            AppToExt::State {
                roots: Some(found), ..
            } => assert_eq!(found, roots),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// The v3 sync the extension sends today, without the report field.
    #[test]
    fn a_sync_message_without_applied_roots_still_decodes() {
        let json = r#"{"type":"sync","protocol_version":3,"host_bundle_id":"com.example.app",
            "host_instance":"123-456","model_version":4}"#;
        let message: ExtToApp = decode(json).expect("the v3 shape still decodes");
        match message {
            ExtToApp::Sync {
                applied_roots,
                model_version,
                ..
            } => {
                assert!(applied_roots.is_none());
                assert_eq!(model_version, 4);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// The report the extension sends after installing a set: the version is the app's, so the app
    /// can match the answer to the request it made.
    #[test]
    fn the_applied_roots_are_reported_with_their_version() {
        let message = ExtToApp::Sync {
            protocol_version: PROTOCOL_VERSION,
            host_bundle_id: "com.example.app".into(),
            host_instance: "123-456".into(),
            model_version: 4,
            applied_roots_version: Some(9),
            applied_roots_volumes: 0,
            applied_roots: Some(RootSet {
                version: 9,
                paths: vec!["/".into()],
            }),
        };
        let encoded = encode(&message).expect("small enough");
        let decoded: ExtToApp = decode(&encoded).expect("decodes");
        match decoded {
            ExtToApp::Sync {
                applied_roots: Some(roots),
                applied_roots_version: Some(version),
                ..
            } => {
                assert_eq!(version, 9, "the heartbeat carries the applied version");
                assert_eq!(roots.version, 9);
                assert_eq!(roots.paths, vec!["/".to_string()]);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// The v3 decoder an appex process left over by an update still has: no roots anywhere, and a
    /// unit `Quit`. Everything the current app sends must still be readable by it.
    #[allow(dead_code)] // Decoded only for its shape; the fields exist so the v3 keys are required.
    #[derive(Debug, serde::Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum FrozenV3AppToExt {
        State {
            protocol_version: u32,
            host_bundle_id: String,
            host_instance: String,
            model: Option<MenuModel>,
        },
        Ack {
            request_id: String,
        },
        Quit,
    }

    /// The actual quit the app sends (an instance on the v3 `quit` tag) is still a quit for a v3
    /// extension: measured, serde accepts the extra key on an internally-tagged unit variant.
    #[test]
    fn the_addressed_quit_is_still_a_quit_for_a_v3_extension() {
        let sent = AppToExt::Quit {
            host_instance: Some("123-456".into()),
        };
        let json = encode(&sent).expect("small enough");
        let frozen: FrozenV3AppToExt = serde_json::from_str(&json).expect("v3 reads it");
        assert!(matches!(frozen, FrozenV3AppToExt::Quit));
        match decode::<AppToExt>(&json).expect("current decoder reads it") {
            AppToExt::Quit { host_instance } => {
                assert_eq!(host_instance.as_deref(), Some("123-456"))
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        // A v3 app that sends the bare form is still understood.
        match decode::<AppToExt>(r#"{"type":"quit"}"#).expect("bare quit decodes") {
            AppToExt::Quit { host_instance } => assert!(host_instance.is_none()),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// A roots-bearing State is still readable by the v3 decoder: the field is additive, so the
    /// leftover extension keeps its boot-volume coverage instead of dropping the message.
    #[test]
    fn a_roots_state_is_still_readable_by_a_v3_extension() {
        let sent = AppToExt::State {
            protocol_version: PROTOCOL_VERSION,
            host_bundle_id: "com.example.app".into(),
            host_instance: "123-456".into(),
            model: None,
            roots: Some(RootSet {
                version: 2,
                paths: vec!["/".into(), "/Volumes/vm".into()],
            }),
        };
        let json = encode(&sent).expect("small enough");
        let frozen: FrozenV3AppToExt = serde_json::from_str(&json).expect("v3 reads it");
        assert!(matches!(frozen, FrozenV3AppToExt::State { .. }));
    }
}
