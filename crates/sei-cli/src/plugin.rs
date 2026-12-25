//! `sei plugin`: programs that others made and that add something to a project. What one is and
//! wants is read from its package alone. Nothing of it runs before the user approved it.
use crate::{by_a_person, call, fail, line};
use sei_control::plugin::{self, Package};
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(clap::Subcommand)]
pub enum Plugin {
    /// Make a package of a folder with a plugin.json in it.
    Pack {
        folder: PathBuf,
        /// Sign it with this key, so its users can tell that the next version is yours too.
        #[arg(long, value_name = "FILE")]
        key: Option<PathBuf>,
        /// Where it goes. Without it, <name>-<version>.sei-plugin in this folder.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Make a key to sign packages with. Who has the file can publish as you.
    Key { file: PathBuf },
    /// Say what is in a package and what it asks for. Needs neither a Space nor a network, and
    /// runs nothing of it.
    Inspect {
        package: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Say what a package would get in a project, and what is different from the version there.
    /// With --approve, install it.
    Install {
        package: PathBuf,
        /// The full ID of the project.
        #[arg(long)]
        project: String,
        /// Install exactly the package with this digest.
        #[arg(long, value_name = "DIGEST", conflicts_with = "refuse")]
        approve: Option<String>,
        /// The key that it is signed with. Whoever made it counts, not only what is in it.
        #[arg(long, value_name = "KEY", requires = "approve")]
        publisher: Option<String>,
        /// Remember that you do not want the package with this digest.
        #[arg(long, value_name = "DIGEST")]
        refuse: Option<String>,
        /// Put it in place without asking, if `sei plugin trust` allows that.
        #[arg(long, conflicts_with_all = ["approve", "refuse"])]
        update: bool,
        #[arg(long)]
        json: bool,
    },
    /// Let later versions of a signed plugin take its place by themselves, as long as they are by
    /// the same author, want nothing more and take nothing away that you chose.
    Trust {
        /// The full ID of the plugin.
        plugin: String,
        /// Look at each version yourself again.
        #[arg(long)]
        end: bool,
    },
    /// Never run an earlier version again. What it still carried on stops until you end it.
    Refuse {
        /// The digest of the version, as `sei plugin list` shows it.
        digest: String,
        #[arg(long)]
        project: String,
    },
    /// List the plugins of a project with what each may do, and all that you decided about them.
    /// Without a project, the plugins of all.
    List {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Take a plugin out of its project. What it does right now ends.
    Remove { plugin: String },
    /// Have a project get a capability, such as ci.check, from this plugin and no other.
    Bind {
        /// The full ID of the plugin.
        plugin: String,
        capability: String,
        #[arg(long, default_value_t = 1)]
        version: u32,
        /// Let it take the place of the plugin that the project gets this from now.
        #[arg(long)]
        instead: bool,
    },
    /// Have a project get a capability from no plugin.
    Unbind {
        #[arg(long)]
        project: String,
        capability: String,
        #[arg(long, default_value_t = 1)]
        version: u32,
    },
    /// Ask for a capability and print the answer as JSON.
    Call {
        capability: String,
        /// The full ID of the project, which then gets the answer from the plugin you chose.
        #[arg(long, required_unless_present = "plugin", conflicts_with = "plugin")]
        project: Option<String>,
        /// Ask this plugin, also if the project gets the capability from another one.
        #[arg(long)]
        plugin: Option<String>,
        #[arg(long, default_value_t = 1)]
        version: u32,
        /// What it takes, as JSON.
        #[arg(long, default_value = "{}")]
        input: String,
    },
    /// Let a plugin carry on work after certain events of a channel. It says what comes next, and
    /// Sei does it: wait for another event, or have an agent do something.
    On {
        /// The full ID of the plugin.
        plugin: String,
        workflow: String,
        /// The channel that the events come from, of the kind github or webhook.
        #[arg(long)]
        channel: String,
        /// Begin with these kinds of events, such as check_run.completed.
        #[arg(
            long = "event",
            value_name = "KIND",
            value_delimiter = ',',
            required = true
        )]
        events: Vec<String>,
        /// Only if the event says this, such as `check_run.conclusion=failure`. Repeat for each.
        #[arg(long = "match", value_name = "PATH=VALUE", value_parser = crate::tasks::says)]
        matches: Vec<(String, String)>,
        #[arg(long, default_value_t = 1)]
        version: u32,
        /// Its Tasks start without your look at them, each in a sandbox. You still decide about
        /// what they deliver.
        #[arg(long)]
        start: bool,
    },
    /// End such a rule, and whatever a plugin carries on because of it. Its Tasks stay.
    Off {
        /// The ID of the rule, as `sei plugin flows` shows it.
        rule: String,
    },
    /// Show what plugins carry on in a project, and what each waits for.
    Flows {
        #[arg(long)]
        project: String,
        #[arg(long)]
        json: bool,
    },
    /// Have a plugin asked before, or told after, some of what leaves its project: a delivery, a
    /// push of an agent, an answer in a channel. What it is asked before is not done unless it
    /// agrees.
    Hook {
        /// The full ID of the plugin.
        plugin: String,
        hook: String,
    },
    /// Ask or tell it no more.
    Unhook {
        /// The ID of the hook, as `sei plugin hooks` shows it.
        hook: String,
    },
    /// Show which plugins of a project are asked before what, and which are told.
    Hooks {
        #[arg(long)]
        project: String,
        #[arg(long)]
        json: bool,
    },
    /// Let a plugin have one of its requests sent to a service outside, with a credential that Sei
    /// keeps. `sei plugin inspect` shows all that it sends. Sei sends it once, and the plugin
    /// never sees the credential.
    Allow {
        /// The full ID of the plugin.
        plugin: String,
        request: String,
        /// The name of a `service` in config.toml whose address the request goes to.
        #[arg(long)]
        credential: String,
        /// Only if its input says this, such as `branch=main`. Repeat for each.
        #[arg(long = "match", value_name = "PATH=VALUE", value_parser = crate::tasks::says)]
        matches: Vec<(String, String)>,
    },
    /// Take such a permission back.
    Disallow {
        /// The ID of the permission, as `sei plugin requests` shows it.
        permission: String,
    },
    /// Show which requests of plugins you allowed in a project, and what was sent.
    Requests {
        #[arg(long)]
        project: String,
        #[arg(long)]
        json: bool,
    },
    /// List what plugins have to show, or open one of their panels. Its buttons have IDs then.
    Panel {
        /// The full ID of the plugin.
        #[arg(requires = "panel")]
        plugin: Option<String>,
        panel: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Press a button of a panel that you opened here in the last 10 minutes. It works once, and
    /// only if what it is about is still the same.
    Press {
        /// The ID of the button, as `sei plugin panel` shows it.
        button: String,
        /// What goes into the fields that it takes along, as JSON, such as `{"branch": "main"}`.
        #[arg(long, default_value = "{}")]
        fields: String,
    },
    /// Show what the plugins of a project keep for themselves, and what removed ones left behind.
    Kept {
        #[arg(long)]
        project: String,
        #[arg(long)]
        json: bool,
    },
    /// Give a plugin that you installed again what it kept before you removed it.
    Restore {
        /// The full ID of the plugin that is installed.
        plugin: String,
        /// The ID that it had before, as `sei plugin kept` shows it.
        #[arg(long)]
        from: String,
    },
    /// Delete for good what a plugin keeps for itself, whether it is installed or not. Its Tasks,
    /// and what you decided about it, stay.
    Clear {
        /// The full ID of the plugin.
        plugin: String,
    },
    /// Show who asked which plugin for what in a project, and how it ended, the last one first.
    Calls {
        #[arg(long)]
        project: String,
        #[arg(long)]
        json: bool,
    },
}

fn text<'a>(of: &'a Value, name: &str) -> &'a str {
    of[name].as_str().unwrap_or_default()
}

fn lines(sign: &str, of: &Value) {
    for one in of.as_array().into_iter().flatten() {
        println!("  {sign} {}", line(one.as_str().unwrap_or_default()));
    }
}

/// Say so if something of a version that is out was told to end and was not seen gone.
fn gone(done: &Value) -> Result<(), (u8, String)> {
    match done["not_seen_gone"].as_str() {
        Some(why) => Err((1, format!("but {}", line(why)))),
        None => Ok(()),
    }
}

fn signer(publisher: &Value) -> String {
    match publisher.as_str() {
        Some(key) => format!("signed with the key {key}"),
        None => "not signed, so nobody can tell who made it".to_owned(),
    }
}

fn about(plugin: &Value, unknown: &Value, here: bool) {
    println!(
        "{} {}: {}",
        text(plugin, "package"),
        text(plugin, "version"),
        line(text(&plugin["manifest"], "about"))
    );
    println!("from {}", text(plugin, "source"));
    println!("{}", signer(&plugin["publisher"]));
    println!("digest {}", text(plugin, "digest"));
    let files = plugin["manifest"]["files"].as_object();
    println!("{} files", files.map_or(0, |files| files.len()));
    if !here {
        println!(
            "it has no program for this machine ({})",
            sei_plugin::manifest::system()
        );
    }
    for name in unknown.as_array().into_iter().flatten() {
        println!(
            "it also says {:?}, which this version of Sei does not know and leaves out",
            name.as_str().unwrap_or_default()
        );
    }
}

/// As the daemon says it.
fn described(package: &Package) -> Value {
    let manifest = &package.manifest;
    json!({
        "plugin": { "package": manifest.id, "version": manifest.version, "source": manifest.source,
            "publisher": package.publisher, "digest": package.digest, "manifest": manifest,
            "asks": manifest.asks() },
        "unknown": manifest.unknown.keys().collect::<Vec<_>>(),
        "here": manifest.program(&sei_plugin::manifest::system()).is_some(),
    })
}

pub async fn run(home: PathBuf, action: Plugin) -> Result<(), (u8, String)> {
    let said = |e: std::io::Error| (1, e.to_string());
    let ask =
        async |method: &str, params: Value| call(&home, method, params, None).await.map_err(fail);
    let whole = |path: &PathBuf| std::path::absolute(path).map_err(said);
    match action {
        Plugin::Pack { folder, key, out } => {
            let key = key
                .map(|key| plugin::read_key(&key))
                .transpose()
                .map_err(said)?;
            let made = match out {
                Some(out) => plugin::pack(&folder, key.as_ref(), &out).map(|made| (made, out)),
                None => {
                    // Its name is in what is packed.
                    let held = tempfile::Builder::new().tempfile_in(".").map_err(said)?;
                    plugin::pack(&folder, key.as_ref(), held.path()).and_then(|made| {
                        let name = made.manifest.id.replace('/', "-");
                        let out =
                            PathBuf::from(format!("{name}-{}.sei-plugin", made.manifest.version));
                        std::fs::rename(held.path(), &out)?;
                        Ok((made, out))
                    })
                }
            };
            let (made, out) = made.map_err(said)?;
            println!("{}", out.display());
            println!("digest {}", made.digest);
        }
        Plugin::Key { file } => {
            by_a_person().map_err(fail)?;
            println!("your key is {}", plugin::new_key(&file).map_err(said)?);
        }
        Plugin::Inspect { package, json } => {
            let found = described(&plugin::open(&package).map_err(said)?);
            if json {
                println!("{found}");
                return Ok(());
            }
            about(&found["plugin"], &found["unknown"], found["here"] == true);
            println!("it asks to:");
            lines("-", &found["plugin"]["asks"]);
        }
        Plugin::Install {
            package,
            project,
            approve,
            publisher,
            refuse,
            update,
            json,
        } => {
            let path = whole(&package)?;
            let params = json!({ "path": path, "project_id": project });
            if update {
                let done = ask("plugin.update", params).await?;
                match json {
                    true => println!("{done}"),
                    false => println!("installed {} {}", text(&done, "id"), text(&done, "version")),
                }
                return gone(&done);
            }
            if approve.is_none() && refuse.is_none() {
                let found = ask("plugin.look", params).await?;
                if json {
                    println!("{found}");
                    return Ok(());
                }
                compare(&found);
                return Ok(());
            }
            by_a_person().map_err(fail)?;
            let mut params = params;
            params["approve"] = json!(approve.is_some());
            params["digest"] = json!(approve.or(refuse));
            params["publisher"] = json!(publisher);
            let done = ask("plugin.decide", params).await?;
            match (json, done["refused"].as_str()) {
                (true, _) => println!("{done}"),
                (false, Some(_)) => println!("refused; nothing was installed"),
                (false, None) => {
                    println!("installed {}", text(&done, "id"));
                    let kept = ask("plugin.kept", json!({ "project_id": project })).await?;
                    let left = kept["kept"].as_array().into_iter().flatten();
                    let same = ["package", "source", "publisher"];
                    for one in left.filter(|one| {
                        one["removed_at"].is_string()
                            && one["publisher"].is_string()
                            && same.iter().all(|name| one[name] == done[name])
                    }) {
                        println!(
                            "it kept something here before you removed it. `sei plugin restore {} --from {}` gives it back, `sei plugin clear {1}` deletes it",
                            text(&done, "id"),
                            text(one, "plugin")
                        );
                    }
                }
            }
            return gone(&done);
        }
        Plugin::Trust { plugin, end } => {
            by_a_person().map_err(fail)?;
            ask("plugin.follow", json!({ "plugin_id": plugin, "on": !end })).await?;
            match end {
                true => println!("you look at each version of {plugin} yourself"),
                false => println!("later versions of {plugin} can take its place"),
            }
        }
        Plugin::Refuse { digest, project } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "digest": digest, "project_id": project });
            let done = ask("plugin.refuse", params).await?;
            println!("refused; {digest} never runs in this project again");
            return gone(&done);
        }
        Plugin::List { project, json } => {
            let found = ask("plugin.list", json!({ "project_id": project })).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            for one in found["plugins"].as_array().into_iter().flatten() {
                println!(
                    "{}  {} {}  in {}",
                    text(one, "id"),
                    text(one, "package"),
                    text(one, "version"),
                    text(one, "project")
                );
                if let Some(why) = one["broken"].as_str() {
                    println!("  cannot be used: {}; install it again", line(why));
                }
                lines("may", &one["asks"]);
            }
            for one in found["bindings"].as_array().into_iter().flatten() {
                println!(
                    "gets {} {} from {}",
                    text(one, "capability"),
                    one["version"],
                    text(one, "plugin")
                );
                if let Some(why) = one["broken"].as_str() {
                    println!("  paused: {}", line(why));
                }
            }
            for one in found["decisions"].as_array().into_iter().flatten() {
                let what = if one["approved"] == true {
                    "approved"
                } else {
                    "refused"
                };
                println!(
                    "{}  {what} {} {}  digest {}",
                    text(one, "decided_at"),
                    text(one, "package"),
                    text(one, "version"),
                    text(one, "digest")
                );
            }
        }
        Plugin::Remove { plugin } => {
            by_a_person().map_err(fail)?;
            let done = ask("plugin.remove", json!({ "plugin_id": plugin })).await?;
            println!("removed {plugin}");
            return gone(&done);
        }
        Plugin::Bind {
            plugin,
            capability,
            version,
            instead,
        } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "plugin_id": plugin, "capability": capability, "version": version,
                "instead": instead });
            ask("plugin.bind", params).await?;
            println!("the project gets {capability} {version} from {plugin}");
        }
        Plugin::Unbind {
            project,
            capability,
            version,
        } => {
            by_a_person().map_err(fail)?;
            let params =
                json!({ "project_id": project, "capability": capability, "version": version });
            ask("plugin.unbind", params).await?;
            println!("the project gets {capability} {version} from no plugin");
        }
        Plugin::Call {
            capability,
            project,
            plugin,
            version,
            input,
        } => {
            by_a_person().map_err(fail)?;
            let input: Value = serde_json::from_str(&input)
                .map_err(|e| (64, format!("--input is no JSON: {e}")))?;
            let params = json!({ "project_id": project, "plugin_id": plugin, "version": version,
                "capability": capability, "input": input });
            println!("{:#}", ask("plugin.call", params).await?["output"]);
        }
        Plugin::On {
            plugin,
            workflow,
            channel,
            events,
            matches,
            version,
            start,
        } => {
            by_a_person().map_err(fail)?;
            let matches: std::collections::BTreeMap<_, _> = matches.into_iter().collect();
            let params = json!({ "plugin_id": plugin, "workflow": workflow, "version": version,
                "channel_id": channel, "events": events, "matches": matches, "starts": start });
            let made = ask("plugin.on", params).await?;
            println!("rule {}", text(&made, "id"));
        }
        Plugin::Off { rule } => {
            by_a_person().map_err(fail)?;
            ask("plugin.off", json!({ "rule_id": rule })).await?;
            println!("ended {rule}");
        }
        Plugin::Flows { project, json } => {
            let found = ask("plugin.flows", json!({ "project_id": project })).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            for rule in found["rules"].as_array().into_iter().flatten() {
                let kinds = rule["kinds"].as_array().into_iter().flatten();
                let mut when: Vec<_> = kinds.filter_map(|k| k.as_str()).map(line).collect();
                let says = rule["says"].as_object().into_iter().flatten();
                when.extend(says.map(|(at, text)| {
                    line(&format!("{at}={}", text.as_str().unwrap_or_default()))
                }));
                let starts = if rule["starts"] == true {
                    ", and its Tasks start by themselves"
                } else {
                    ""
                };
                println!(
                    "{}  {} by {} for {}{starts}",
                    text(rule, "id"),
                    text(rule, "workflow"),
                    text(rule, "plugin"),
                    when.join(", ")
                );
            }
            for flow in found["flows"].as_array().into_iter().flatten() {
                let task = flow["task_id"].as_str().map(|id| format!("  {id}"));
                println!(
                    "{}  {}  {}{}  {}",
                    text(flow, "id"),
                    text(flow, "phase"),
                    line(text(flow, "began_by")),
                    task.unwrap_or_default(),
                    line(text(flow, "note"))
                );
                if let Some(on) = flow["waits_for"].as_object() {
                    println!(
                        "  waits until {} for {}",
                        text(flow, "due_at"),
                        line(&json!(on).to_string())
                    );
                }
            }
        }
        Plugin::Hook { plugin, hook } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "plugin_id": plugin, "hook": hook });
            print_hook(&ask("plugin.hook", params).await?);
        }
        Plugin::Unhook { hook } => {
            by_a_person().map_err(fail)?;
            ask("plugin.unhook", json!({ "hook_id": hook })).await?;
            println!("ended {hook}");
        }
        Plugin::Hooks { project, json } => {
            let found = ask("plugin.hooks", json!({ "project_id": project })).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            (found["hooks"].as_array().into_iter().flatten()).for_each(print_hook);
        }
        Plugin::Allow {
            plugin,
            request,
            credential,
            matches,
        } => {
            by_a_person().map_err(fail)?;
            let matches: std::collections::BTreeMap<_, _> = matches.into_iter().collect();
            let params = json!({ "plugin_id": plugin, "request": request,
                "credential": credential, "matches": matches });
            print_request(&ask("plugin.allow", params).await?);
        }
        Plugin::Disallow { permission } => {
            by_a_person().map_err(fail)?;
            ask("plugin.disallow", json!({ "permission_id": permission })).await?;
            println!("ended {permission}");
        }
        Plugin::Requests { project, json } => {
            let found = ask("plugin.requests", json!({ "project_id": project })).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            (found["allowed"].as_array().into_iter().flatten()).for_each(print_request);
            for one in found["sent"].as_array().into_iter().flatten() {
                println!(
                    "{}  {}  {}  {}",
                    text(one, "operation_id"),
                    text(one, "state"),
                    line(text(one, "destination")),
                    line(one["external_ref"].as_str().unwrap_or(text(one, "reason")))
                );
            }
        }
        Plugin::Panel {
            plugin: Some(plugin),
            panel: Some(panel),
            json,
        } => {
            let params = json!({ "plugin_id": plugin, "panel": panel });
            let found = ask("plugin.panel", params).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            println!("{}, by {}", text(&found, "panel"), text(&found, "package"));
            println!("{}", line(text(&found, "summary")));
            let body = found["body"].as_array().map_or(&[][..], Vec::as_slice);
            match sei_plugin::panel::known(body) {
                true => draw(body, 0),
                false => println!("upgrade Sei to see more of it, and to do something here"),
            }
        }
        Plugin::Panel { json, .. } => {
            let found = ask("plugin.panels", json!({})).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            for one in found["panels"].as_array().into_iter().flatten() {
                println!(
                    "{}  {}  {}: {}",
                    text(one, "plugin_id"),
                    text(one, "panel"),
                    text(one, "package"),
                    line(text(one, "about"))
                );
            }
        }
        Plugin::Press { button, fields } => {
            by_a_person().map_err(fail)?;
            let fields: Value = serde_json::from_str(&fields)
                .map_err(|e| (64, format!("--fields is no JSON: {e}")))?;
            let params = json!({ "button_id": button, "fields": fields });
            println!("{:#}", ask("plugin.press", params).await?["output"]);
        }
        Plugin::Kept { project, json } => {
            let found = ask("plugin.kept", json!({ "project_id": project })).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            for one in found["kept"].as_array().into_iter().flatten() {
                println!(
                    "{}  {} {}  {} notes, {} bytes, in form {}, {}",
                    text(one, "plugin"),
                    text(one, "package"),
                    text(one, "version"),
                    one["notes"],
                    one["bytes"],
                    one["format"],
                    match one["removed_at"].as_str() {
                        Some(at) => format!("set aside since {at}"),
                        None => format!("last changed {}", text(one, "updated_at")),
                    }
                );
            }
        }
        Plugin::Restore { plugin, from } => {
            by_a_person().map_err(fail)?;
            ask(
                "plugin.restore",
                json!({ "plugin_id": plugin, "from": from }),
            )
            .await?;
            println!("{plugin} has what {from} kept");
        }
        Plugin::Clear { plugin } => {
            by_a_person().map_err(fail)?;
            ask("plugin.clear", json!({ "plugin_id": plugin })).await?;
            println!("deleted what {plugin} kept");
        }
        Plugin::Calls { project, json } => {
            let found = ask("plugin.calls", json!({ "project_id": project })).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            for one in found["calls"].as_array().into_iter().flatten() {
                let by = match (one["parent"].as_i64(), one["session"].as_str()) {
                    (Some(parent), _) => format!("call {parent}"),
                    (None, Some(session)) => session.to_owned(),
                    (None, None) => "you".to_owned(),
                };
                println!(
                    "{}  {}  {} {}  asked by {by}  {}  {}",
                    one["id"],
                    text(one, "began_at"),
                    text(one, "capability"),
                    one["version"],
                    one["outcome"].as_str().unwrap_or("at work"),
                    line(text(one, "why"))
                );
            }
        }
    }
    Ok(())
}

/// The parts of a panel, as text.
fn draw(body: &[Value], deep: usize) {
    use sei_plugin::panel::{Part, Tone, part};
    let toned = |tone: Option<Tone>| match tone {
        Some(Tone::Good) => "[good] ",
        Some(Tone::Warn) => "[warning] ",
        Some(Tone::Bad) => "[bad] ",
        None => "",
    };
    let edge = "  ".repeat(deep);
    for one in body {
        match part(one) {
            Ok(Some(Part::Text { text, tone })) => {
                for text in text.lines() {
                    println!("{edge}{}{}", toned(tone), line(text));
                }
            }
            Ok(Some(Part::Facts { facts })) => {
                for (name, is) in facts {
                    println!("{edge}{}: {}", line(&name), line(&is));
                }
            }
            Ok(Some(Part::List { items })) => {
                for item in items {
                    let detail = item.detail.map(|text| format!(": {}", line(&text)));
                    println!(
                        "{edge}- {}{}{}",
                        toned(item.tone),
                        line(&item.title),
                        detail.unwrap_or_default()
                    );
                }
            }
            Ok(Some(Part::Field(field))) => println!(
                "{edge}{} ({}): {}",
                line(&field.label),
                match field.options.is_empty() {
                    true => field.name,
                    false => line(&format!("{}, one of {}", field.name, json!(field.options))),
                },
                line(&json!(field.value).to_string())
            ),
            Ok(Some(Part::Button(button))) => println!(
                "{edge}[{}] {}, which asks for {} {}{}{}",
                line(&button.label),
                text(one, "button_id"),
                line(&button.does),
                line(&json!(button.input).to_string()),
                match button.with.is_empty() {
                    true => String::new(),
                    false => line(&format!(" with {}", button.with.join(", "))),
                },
                if one["changes"] == true {
                    " and can change things"
                } else {
                    ""
                }
            ),
            Ok(Some(Part::Group { title, body })) => {
                println!("{edge}{}", line(&title));
                draw(&body, deep + 1);
            }
            _ => {}
        }
    }
}

fn print_hook(hook: &Value) {
    let acts = hook["acts"].as_array().into_iter().flatten();
    let acts: Vec<_> = acts.filter_map(Value::as_str).collect();
    let does = match hook["vetoes"] == true {
        true => "has to agree before each",
        false => "is told of each",
    };
    println!(
        "{}  {} of {} {does} {}",
        text(hook, "id"),
        text(hook, "hook"),
        text(hook, "package"),
        acts.join(", ")
    );
    if let Some(why) = hook["broken"].as_str() {
        println!("  cannot be asked: {}", line(why));
    }
}

fn print_request(one: &Value) {
    let only = one["only"].as_object().filter(|only| !only.is_empty());
    println!(
        "{}  {} of {} with {}{}",
        text(one, "id"),
        text(one, "request"),
        text(one, "package"),
        text(one, "credential"),
        only.map_or(String::new(), |only| format!(
            ", only for {}",
            line(&json!(only).to_string())
        ))
    );
    if let Some(why) = one["broken"].as_str() {
        println!("  not sent any more: {}", line(why));
    }
}

fn compare(found: &Value) {
    let plugin = &found["plugin"];
    about(plugin, &found["unknown"], found["here"] == true);
    let there = &found["installed"];
    match (there["digest"].as_str(), there["continues"] == true) {
        (None, _) => println!("the project has no plugin with this name"),
        (Some(digest), _) if digest == text(plugin, "digest") => {
            println!("exactly this is installed");
        }
        (Some(_), true) => println!(
            "it goes on from {} by the same author",
            text(there, "version")
        ),
        (Some(_), false) => println!(
            "the project has {} {} from {}, {}. Nothing shows that this is by the same author, so it would take its place and inherit nothing",
            text(plugin, "package"),
            text(there, "version"),
            text(there, "source"),
            signer(&there["publisher"])
        ),
    }
    println!("it would get:");
    lines("+", &found["adds"]);
    let adds = found["adds"].as_array();
    let old = plugin["asks"].as_array().into_iter().flatten();
    for one in old.filter(|one| !adds.is_some_and(|adds| adds.contains(one))) {
        println!("    {}", line(one.as_str().unwrap_or_default()));
    }
    lines("-", &found["drops"]);
    let key = plugin["publisher"].as_str();
    let key = key.map(|key| format!(" --publisher {key}"));
    println!(
        "approve it with `--approve {}{}`",
        text(plugin, "digest"),
        key.unwrap_or_default()
    );
}
