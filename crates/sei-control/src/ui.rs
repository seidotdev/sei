//! The seam between the daemon and the ways to describe a panel. What a panel is about, who may
//! see it and what a button does are the daemon's. A way to describe panels only says how they
//! look to a client, reads what the client says of them, and checks those that others made.
use sei_plugin::panel::Panel;
use sei_types::error::SeiError;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// Shown for a panel of which nothing can be said safely.
pub(crate) const NOTHING: &str = "This panel cannot be shown right now.";

/// Something that the Space itself has to show.
pub(crate) enum Scene<'a> {
    /// What a plugin says, with the ID of each of its buttons, in their order.
    Panel {
        panel: &'a Panel,
        buttons: &'a [String],
    },
    Diff {
        title: &'a str,
        patch: &'a str,
        truncated: bool,
    },
    /// It is only shown. Nothing in it approves anything.
    Approval {
        gate: &'a str,
        title: &'a str,
        details: &'a [String],
    },
}

/// A panel as a client is given it. It can be drawn from this alone.
#[derive(Debug, PartialEq)]
pub(crate) struct Drawn {
    pub catalog: String,
    pub operations: Vec<Value>,
}

/// A panel that somebody else made, checked.
#[derive(Debug, PartialEq)]
pub(crate) struct Made {
    /// What its maker calls it.
    pub surface: String,
    pub drawn: Drawn,
    /// What can be said of it to everybody who may know of it, without anything that was filled in.
    pub summary: String,
    /// Its maker wants all that is filled in with every message.
    pub wants_model: bool,
}

/// All that somebody else said about panels at once, checked.
#[derive(Debug, Default)]
pub(crate) struct Taken {
    pub panels: Vec<Made>,
    /// Those that their maker took back, by what it calls them.
    pub gone: Vec<String>,
}

/// What a client says of a panel.
#[derive(Debug, PartialEq)]
pub(crate) enum Up {
    /// A button of a plugin, with what is in the fields that it takes along.
    Press {
        button: String,
        fields: Map<String, Value>,
    },
    /// Something was used in a panel that somebody else made.
    Did { name: String },
    /// The client cannot work something out itself and asks who made the panel.
    Call { id: String, function: String },
    /// What came of a function that the client was asked to run.
    Answer { id: String },
    /// The client could not show it.
    Fault { code: String, message: String },
}

/// Why a panel that somebody else made is not taken.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub error: Box<SeiError>,
    /// The same for its maker, in the words of what it speaks.
    pub reply: Option<Value>,
}

/// One version of a way to describe panels. It is asked by many at once, and keeps nothing.
pub(crate) trait Interface: Send + Sync {
    /// The catalogs of parts that panels can be made of here.
    fn catalogs(&self) -> Vec<String>;
    /// Those of them that a client says it can draw, of what it says in the words of this version.
    fn understood(&self, capabilities: &Value) -> Result<Vec<String>, SeiError>;
    /// Nothing if the client has none of the catalogs that it could be made of.
    fn draw(&self, surface: &str, scene: &Scene, catalogs: &[String]) -> Option<Drawn>;
    /// Panels that somebody else made, from their beginning.
    fn take(&self, operations: &[Value]) -> Result<Taken, Refusal>;
    /// What a client says of the panel `surface`, which it was shown like this.
    fn read(&self, surface: &str, shown: &[Value], message: &Value) -> Result<Up, SeiError>;
    /// The data of the panel `surface` that these make.
    fn model(&self, surface: &str, operations: &[Value]) -> Value;
    /// The same panel with other data.
    fn filled(&self, operations: &[Value], model: &Value) -> Vec<Value>;
    /// All places in the data of the panel that something can be filled in at, or is.
    fn places(&self, surface: &str, operations: &[Value]) -> BTreeSet<String>;
    /// Whether what a client says it took along from the data of a panel is what is there.
    fn agrees(&self, surface: &str, shown: &[Value], message: &Value) -> bool;
    /// The data of panels by their names, as a client sends it along with what the user says.
    fn models(&self, given: &Value) -> Result<Map<String, Value>, SeiError>;
    /// The same for whoever made them.
    fn tells(&self, models: Map<String, Value>) -> Value;
    /// What a client may be sent, for whoever makes panels.
    fn offers(&self) -> Value;
    /// The answer to a client that asked for a function which nobody here has.
    fn unknown_function(&self, id: &str, function: &str) -> Value;
}
