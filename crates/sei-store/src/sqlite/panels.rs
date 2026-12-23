//! The buttons in the panels of plugins that somebody has open.
use super::{
    StoreError, StorePool,
    project::{NOW, new_id},
};
use rusqlite::OptionalExtension;
use sei_types::{
    id::{ButtonId, DeviceId, PluginId},
    store::{PanelButton, PanelStore, StoreResult},
};
use serde_json::Value;

/// How long a button can be pressed after its panel was opened, in minutes.
const LASTS: u32 = 10;

impl PanelStore for StorePool {
    async fn show_buttons(
        &self,
        panel: &PanelButton,
        buttons: &[Value],
    ) -> StoreResult<Vec<ButtonId>> {
        let (panel, buttons) = (panel.clone(), buttons.to_vec());
        self.queued(move |tx| {
            // A pressed one is remembered for a day, so that it can say so.
            tx.execute_batch(
                "DELETE FROM plugin_buttons WHERE expires_at<strftime('%Y-%m-%dT%H:%M:%fZ','now',iif(pressed_at IS NULL,'-0 days','-1 days'))",
            )?;
            let mut ids = Vec::new();
            for button in buttons {
                let id: ButtonId = new_id("btn_");
                tx.execute(
                    "INSERT INTO plugin_buttons(id,plugin_id,generation,panel,revision,button_json,device_id,expires_at)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||?8||' minutes'))",
                    (
                        id.to_string(),
                        panel.plugin.to_string(),
                        panel.generation,
                        &panel.panel,
                        &panel.revision,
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

    async fn button(&self, id: ButtonId) -> StoreResult<PanelButton> {
        self.reading(move |db| {
            let found: Option<(String, i64, String, String, String, Option<String>)> = db
                .query_row(
                    "SELECT plugin_id,generation,panel,revision,button_json,device_id FROM plugin_buttons WHERE id=?",
                    [id.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()?;
            let (plugin, generation, panel, revision, button, device) =
                found.ok_or(StoreError::CannotRun("this button is too old; open the panel again"))?;
            let plugin: PluginId = plugin.parse().map_err(|_| StoreError::Reconcile)?;
            let device: Option<DeviceId> = (device.map(|id| id.parse()).transpose())
                .map_err(|_| StoreError::Reconcile)?;
            Ok(PanelButton {
                plugin,
                generation,
                panel,
                revision,
                button: serde_json::from_str(&button)?,
                device,
            })
        })
        .await
    }

    async fn press_button(&self, id: ButtonId, device: Option<DeviceId>) -> StoreResult<()> {
        self.queued(move |tx| {
            let device = device.map(|id| id.to_string());
            let id = id.to_string();
            let pressed = tx.execute(
                &format!(
                    "UPDATE plugin_buttons AS b SET pressed_at={NOW} WHERE id=?1 AND device_id IS ?2 AND pressed_at IS NULL
                       AND expires_at>{NOW} AND EXISTS(SELECT 1 FROM plugins p WHERE p.id=b.plugin_id
                         AND p.removed_at IS NULL AND p.generation=b.generation)"
                ),
                (&id, &device),
            )?;
            if pressed == 1 {
                return Ok(());
            }
            let before = "SELECT 1 FROM plugin_buttons WHERE id=? AND device_id IS ? AND pressed_at IS NOT NULL";
            Err(StoreError::CannotRun(match tx.prepare(before)?.exists((&id, &device))? {
                true => "this button was pressed already; open the panel again to see what became of it",
                false => "this button is too old, or not yours; open the panel again",
            }))
        })
        .await
    }
}
