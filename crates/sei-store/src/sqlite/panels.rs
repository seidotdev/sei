//! The panels that somebody has open, and the buttons in them.
use super::{
    StoreError, StorePool, drafts,
    project::{NOW, new_id},
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, ButtonId, DeviceId, PanelId},
    store::{
        DraftEdit, DraftSeen, DraftView, Maker, PanelButton, PanelContent, PanelStore, PanelView,
        StoreResult,
    },
};
use serde_json::Value;

type Result<T> = std::result::Result<T, StoreError>;

/// How long a button can be pressed after its panel was opened, in minutes.
const LASTS: u32 = 10;
pub(super) const CHANGED: &str = "the panel has changed since you saw it; open it again and look";

fn id<T: std::str::FromStr>(text: &str) -> Result<T> {
    text.parse().map_err(|_| StoreError::Reconcile)
}

fn read(db: &Connection, panel: PanelId) -> Result<Option<PanelView>> {
    type Row = (Option<String>, Option<i64>, Option<String>, String, String);
    type Rest = (
        Option<String>,
        i64,
        String,
        String,
        bool,
        bool,
        Option<String>,
        Option<String>,
    );
    let found: Option<(Row, Rest)> = db
        .query_row(
            "SELECT n.plugin_id,n.generation,n.session_id,n.name,n.mark,
               n.interface,n.revision,n.content_json,n.summary,n.wants_model,
               n.closed_at IS NOT NULL OR (n.plugin_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM plugins p
                 WHERE p.id=n.plugin_id AND p.removed_at IS NULL AND p.generation=n.generation)),
               n.model_json,n.allows_json
             FROM panels n WHERE n.id=?",
            [panel.to_string()],
            |r| {
                Ok((
                    (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
                    (
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                        r.get(11)?,
                        r.get(12)?,
                    ),
                ))
            },
        )
        .optional()?;
    let Some((made, now)) = found else {
        return Ok(None);
    };
    let (plugin, generation, session, name, mark) = made;
    let (interface, revision, content, summary, wants_model, closed, model, allows) = now;
    let json = |text: Option<String>| text.map(|text| serde_json::from_str(&text)).transpose();
    let model: Option<Value> = json(model)?;
    let draft = match &model {
        Some(model) => drafts::view(db, panel, model)?,
        None => None,
    };
    let maker = match (plugin, generation, session) {
        (Some(plugin), Some(generation), None) => Maker::Plugin {
            id: id(&plugin)?,
            generation,
        },
        (None, None, Some(session)) => Maker::Agent(id(&session)?),
        _ => return Err(StoreError::Reconcile),
    };
    Ok(Some(PanelView {
        id: panel,
        is: PanelContent {
            maker,
            name,
            mark,
            content: serde_json::from_str(&content)?,
            summary,
            wants_model,
        },
        interface,
        revision,
        closed,
        model,
        draft,
        allows: json(allows)?,
    }))
}

/// The open panel of this name as its maker has it now. Its number, what can be said of it and
/// what is in it change together.
pub(super) fn show(tx: &Transaction<'_>, now: &PanelContent) -> Result<PanelView> {
    let (plugin, generation, session) = match now.maker {
        Maker::Plugin { id, generation } => (Some(id.to_string()), Some(generation), None),
        Maker::Agent(id) => (None, None, Some(id.to_string())),
    };
    // That of another version of the plugin stays as it was, and can be read.
    tx.execute(
        &format!(
            "UPDATE panels SET closed_at={NOW} WHERE plugin_id=?1 AND name=?2 AND generation<>?3 AND closed_at IS NULL"
        ),
        (&plugin, &now.name, generation),
    )?;
    let open: Option<String> = tx
        .query_row(
            "SELECT id FROM panels WHERE (plugin_id=?1 OR session_id=?2) AND name=?3 AND closed_at IS NULL",
            (&plugin, &session, &now.name),
            |r| r.get(0),
        )
        .optional()?;
    let content = now.content.to_string();
    let panel = match open {
        Some(open) => {
            tx.execute(
                &format!(
                    "UPDATE panels SET revision=revision+(mark<>?2),mark=?2,content_json=?3,summary=?4,
                       wants_model=?5,updated_at={NOW}
                     WHERE id=?1 AND (mark<>?2 OR content_json<>?3 OR summary<>?4 OR wants_model<>?5)"
                ),
                (&open, &now.mark, &content, &now.summary, now.wants_model),
            )?;
            id(&open)?
        }
        None => {
            let panel: PanelId = new_id("pnl_");
            tx.execute(
                &format!(
                    "INSERT INTO panels(id,plugin_id,generation,session_id,name,mark,revision,content_json,
                       summary,wants_model,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,1,?7,?8,?9,{NOW},{NOW})"
                ),
                (
                    panel.to_string(),
                    &plugin,
                    generation,
                    &session,
                    &now.name,
                    &now.mark,
                    &content,
                    &now.summary,
                    now.wants_model,
                ),
            )?;
            panel
        }
    };
    read(tx, panel)?.ok_or(StoreError::Reconcile)
}

/// Panels that the agent of a Session made hold what it said: all of them, or those that `turn`
/// or a later one changed.
pub(super) fn forget(tx: &Transaction<'_>, session: &str, turn: Option<&str>) -> Result<()> {
    tx.execute(
        "DELETE FROM panels WHERE session_id=?1 AND (?2 IS NULL OR updated_at>=(
           SELECT created_at FROM physical_sessions WHERE id=?2))",
        (session, turn),
    )?;
    Ok(())
}

impl PanelStore for StorePool {
    async fn open_panels(&self, session: AgentId) -> StoreResult<Vec<PanelView>> {
        self.reading(move |db| {
            let open = "SELECT id FROM panels WHERE session_id=? AND closed_at IS NULL ORDER BY created_at,id";
            let ids: Vec<String> = (db.prepare_cached(open)?)
                .query_map([session.to_string()], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let each = ids.iter().map(|one| read(db, id(one)?)?.ok_or(StoreError::Reconcile));
            each.collect()
        })
        .await
    }

    async fn close_panels(&self, session: AgentId, names: &[String]) -> StoreResult<()> {
        let names = names.to_vec();
        self.queued(move |tx| {
            for name in names {
                tx.execute(
                    &format!("UPDATE panels SET closed_at={NOW} WHERE session_id=? AND name=? AND closed_at IS NULL"),
                    (session.to_string(), name),
                )?;
            }
            Ok(())
        })
        .await
    }

    async fn use_panel(
        &self,
        id: PanelId,
        revision: i64,
        draft: Option<DraftSeen>,
    ) -> StoreResult<()> {
        self.queued(move |tx| {
            drafts::sent(tx, id, draft)?;
            let next = format!(
                "UPDATE panels SET revision=revision+1,updated_at={NOW}
                 WHERE id=? AND revision=? AND closed_at IS NULL"
            );
            match tx.execute(&next, (id.to_string(), revision))? {
                1 => Ok(()),
                _ => Err(StoreError::CannotRun(CHANGED)),
            }
        })
        .await
    }

    async fn show_panel(&self, now: &PanelContent) -> StoreResult<PanelView> {
        let now = now.clone();
        self.queued(move |tx| show(tx, &now)).await
    }

    async fn panel(&self, id: PanelId) -> StoreResult<Option<PanelView>> {
        self.reading(move |db| read(db, id)).await
    }

    async fn draw_panel(
        &self,
        id: PanelId,
        interface: &str,
        model: &Value,
    ) -> StoreResult<PanelView> {
        let (interface, model) = (interface.to_owned(), model.clone());
        self.queued(move |tx| {
            tx.execute(
                "UPDATE panels SET interface=coalesce(interface,?2) WHERE id=?1",
                (id.to_string(), &interface),
            )?;
            let now = read(tx, id)?.ok_or(StoreError::Reconcile)?;
            if now.interface.as_ref() != Some(&interface) || now.model.as_ref() == Some(&model) {
                return Ok(now);
            }
            tx.execute(
                "UPDATE panels SET model_json=? WHERE id=?",
                (model.to_string(), id.to_string()),
            )?;
            drafts::rebase(tx, id, &model)?;
            read(tx, id)?.ok_or(StoreError::Reconcile)
        })
        .await
    }

    async fn move_panel(
        &self,
        id: PanelId,
        revision: i64,
        interface: &str,
        model: &Value,
    ) -> StoreResult<()> {
        let (interface, model) = (interface.to_owned(), model.to_string());
        self.queued(move |tx| {
            let to = format!(
                "UPDATE panels SET interface=?3,revision=revision+1,updated_at={NOW}
                 WHERE id=?1 AND revision=?2 AND closed_at IS NULL AND model_json=?4"
            );
            match tx.execute(&to, (id.to_string(), revision, interface, model))? {
                1 => Ok(()),
                _ => Err(StoreError::CannotRun(CHANGED)),
            }
        })
        .await
    }

    async fn edit_panel(
        &self,
        id: PanelId,
        edits: Vec<DraftEdit>,
    ) -> StoreResult<Vec<StoreResult<DraftView>>> {
        self.queued(move |tx| {
            let now = read(tx, id)?.filter(|now| !now.closed);
            let model = now.as_ref().and_then(|now| now.model.as_ref());
            let (Some(now), Some(model)) = (&now, model) else {
                return Err(StoreError::CannotRun(
                    "this panel is over, so nothing was put in; it can only be read",
                ));
            };
            drafts::edit(tx, id, (now.revision, model), &edits)
        })
        .await
    }

    async fn clear_panel(&self, id: PanelId) -> StoreResult<()> {
        self.queued(move |tx| {
            // It is another one from now on, so that a late edit of before does not come back.
            tx.execute(
                &format!(
                    "UPDATE panels SET revision=revision+1,updated_at={NOW} WHERE id=?1
                     AND EXISTS(SELECT 1 FROM panel_drafts d WHERE d.panel_id=?1)"
                ),
                [id.to_string()],
            )?;
            drafts::drop(tx, id)
        })
        .await
    }

    async fn allow_panel(&self, id: PanelId, allows: Option<&Value>) -> StoreResult<()> {
        let allows = allows.map(Value::to_string);
        self.queued(move |tx| {
            tx.execute(
                "UPDATE panels SET allows_json=? WHERE id=?",
                (allows, id.to_string()),
            )?;
            Ok(())
        })
        .await
    }

    async fn show_buttons(
        &self,
        panel: &PanelButton,
        buttons: &[Value],
    ) -> StoreResult<Vec<ButtonId>> {
        let (panel, buttons) = (panel.clone(), buttons.to_vec());
        self.queued(move |tx| {
            // A pressed one is remembered for a day, so that it can say so.
            tx.execute_batch(
                "DELETE FROM panel_buttons WHERE expires_at<strftime('%Y-%m-%dT%H:%M:%fZ','now',iif(pressed_at IS NULL,'-0 days','-1 days'))",
            )?;
            let mut ids = Vec::new();
            for button in buttons {
                let id: ButtonId = new_id("btn_");
                tx.execute(
                    "INSERT INTO panel_buttons(id,panel_id,revision,button_json,device_id,expires_at)
                     VALUES(?1,?2,?3,?4,?5,strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||?6||' minutes'))",
                    (
                        id.to_string(),
                        panel.panel.to_string(),
                        panel.revision,
                        button.to_string(),
                        panel.device.map(|id| id.to_string()),
                        LASTS,
                    ),
                )?;
                ids.push(id);
            }
            Ok(ids)
        })
        .await
    }

    async fn button(&self, button: ButtonId) -> StoreResult<PanelButton> {
        self.reading(move |db| {
            let found: Option<(String, i64, String, Option<String>)> = db
                .query_row(
                    "SELECT panel_id,revision,button_json,device_id FROM panel_buttons WHERE id=?",
                    [button.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let (panel, revision, button, device) = found.ok_or(StoreError::CannotRun(
                "this button is too old; open the panel again",
            ))?;
            Ok(PanelButton {
                panel: id(&panel)?,
                revision,
                button: serde_json::from_str(&button)?,
                device: device.map(|device| id::<DeviceId>(&device)).transpose()?,
            })
        })
        .await
    }

    async fn press_button(
        &self,
        id: ButtonId,
        device: Option<DeviceId>,
        draft: Option<DraftSeen>,
    ) -> StoreResult<()> {
        self.queued(move |tx| {
            let device = device.map(|id| id.to_string());
            let id = id.to_string();
            let pressed: Option<String> = tx
                .query_row(
                    &format!(
                        "UPDATE panel_buttons AS b SET pressed_at={NOW} WHERE id=?1 AND device_id IS ?2 AND pressed_at IS NULL
                           AND expires_at>{NOW} AND EXISTS(SELECT 1 FROM panels n JOIN plugins p ON p.id=n.plugin_id
                             WHERE n.id=b.panel_id AND n.revision=b.revision AND n.closed_at IS NULL
                               AND p.removed_at IS NULL AND p.generation=n.generation) RETURNING panel_id"
                    ),
                    (&id, &device),
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(panel) = pressed {
                drafts::sent(tx, self::id(&panel)?, draft)?;
                let next = format!(
                    "UPDATE panels SET revision=revision+1,updated_at={NOW} WHERE id=?"
                );
                tx.execute(&next, [panel])?;
                return Ok(());
            }
            let before = "SELECT 1 FROM panel_buttons WHERE id=? AND device_id IS ? AND pressed_at IS NOT NULL";
            Err(StoreError::CannotRun(match tx.prepare(before)?.exists((&id, &device))? {
                true => "this button was pressed already; open the panel again to see what became of it",
                false => "this button is too old, or not yours, or something was pressed in the panel since; open it again",
            }))
        })
        .await
    }
}
