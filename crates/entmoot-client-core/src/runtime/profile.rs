//! Our display name: saved with the profile and set on the servers we are connected to.

use entmoot_proto::{MAX_DISPLAY_NAME_CHARS, is_valid_display_name};
use tracing::{debug, info, warn};

use super::connection::Slot;
use super::{ActorState, ClientUpdate};

impl ActorState {
    /// Saves `name`, trimmed, as ours and sets it on the servers we are connected to. Servers we
    /// connect to later get it when we authenticate.
    pub(super) async fn set_display_name(&mut self, name: String) {
        let name = name.trim().to_string();
        if !is_valid_display_name(&name) {
            debug!(
                chars = name.chars().count(),
                "refused a display name of the wrong length"
            );
            self.update_tx
                .emit(ClientUpdate::Error(format!(
                    "Display names have 1 to {MAX_DISPLAY_NAME_CHARS} characters."
                )))
                .await;
            return;
        }
        if name != self.config.display_name {
            self.config.display_name.clone_from(&name);
            if let Err(e) = self.store.save_config(&self.config) {
                warn!(error = %e, "failed to persist client config");
            }
            info!(display_name = %name, "display name changed");
        }
        self.update_tx
            .emit(ClientUpdate::DisplayNameChanged(name.clone()))
            .await;

        for slot in [Slot::Viewed, Slot::Background] {
            let Some(conn) = self.servers.get_mut(slot) else {
                continue;
            };
            let server = conn.session.server_name().to_string();
            match conn.session.set_display_name(&name).await {
                Ok(_) => debug!(%server, "display name set on the server"),
                Err(e) => {
                    warn!(%server, error = %e, "failed to set our display name on the server");
                    self.update_tx
                        .emit(ClientUpdate::Error(format!(
                            "Could not change your name on {server}: {e}"
                        )))
                        .await;
                }
            }
        }
    }
}
