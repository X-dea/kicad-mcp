//! KiCad library loading, status polling, listing, and search commands on
//! [`crate::Client`].

use std::time::Duration;

use kicad_ipc_proto as proto;
use proto::kiapi::common::{
    commands::{
        GetLibraryItems, GetLibraryStatuses, LibraryItemsResponse, LibraryStatusResponse,
        LoadAllLibraries, SearchLibraries, SearchLibrariesResponse,
    },
    types::{
        LibraryCommandStatus, LibraryIdentifier, LibraryLoadStatus, LibraryStatusEntry,
        LibraryTableScope, LibraryType, library_command_status,
    },
};

use crate::{Client, Error, Result, tasks::PollOutcome};

impl Client {
    /// Initiates asynchronous loading of all configured libraries of `types`
    /// (empty means all types). Primarily needed in headless `api-server` mode.
    pub fn load_all_libraries(&mut self, types: &[LibraryType]) -> Result<()> {
        let status: LibraryCommandStatus = self.request(&LoadAllLibraries {
            r#type: types.iter().map(|t| *t as i32).collect(),
        })?;
        if status.code() != library_command_status::Code::LcsOk {
            return Err(Error::LibraryCommand {
                code: status.code(),
                message: status.error_message.unwrap_or_default(),
            });
        }
        Ok(())
    }

    fn get_library_statuses(
        &mut self,
        types: &[LibraryType],
        scope: LibraryTableScope,
    ) -> Result<Vec<LibraryStatusEntry>> {
        let reply: LibraryStatusResponse = self.request(&GetLibraryStatuses {
            types: types.iter().map(|t| *t as i32).collect(),
            scope: scope as i32,
        })?;
        Ok(reply.libraries)
    }

    /// Polls KiCad library statuses until no matching library remains in
    /// `LLS_LOADING`, or fails with [`Error::Timeout`] once `timeout` elapses.
    pub fn wait_for_libraries(
        &mut self,
        types: &[LibraryType],
        scope: LibraryTableScope,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<Vec<LibraryStatusEntry>> {
        self.poll_until_deadline(
            timeout,
            poll_interval,
            "KiCad libraries to finish loading",
            |client| {
                let statuses = client.get_library_statuses(types, scope)?;
                if statuses
                    .iter()
                    .all(|entry| entry.status() != LibraryLoadStatus::LlsLoading)
                {
                    Ok(PollOutcome::Ready(statuses))
                } else {
                    Ok(PollOutcome::Pending)
                }
            },
        )
    }

    /// Lists all item identifiers in the requested library `nicknames` (empty
    /// queries every loaded library of `kind`).
    pub fn get_library_items(
        &mut self,
        kind: LibraryType,
        nicknames: &[String],
    ) -> Result<Vec<LibraryIdentifier>> {
        let reply: LibraryItemsResponse = self.request(&GetLibraryItems {
            r#type: kind as i32,
            nickname: nicknames.to_vec(),
        })?;
        Ok(reply.items)
    }

    /// Searches loaded libraries of `kind` using KiCad's library chooser filter
    /// (glob or substring match on item names).
    pub fn search_libraries(
        &mut self,
        kind: LibraryType,
        query: &str,
    ) -> Result<Vec<LibraryIdentifier>> {
        let reply: SearchLibrariesResponse = self.request(&SearchLibraries {
            r#type: kind as i32,
            query: query.to_owned(),
        })?;
        Ok(reply.items)
    }
}
