//! Document lifecycle and generic item CRUD commands on [`crate::Client`].

use std::collections::{HashMap, HashSet};

use kicad_ipc_proto as proto;
use prost_types::Any;
use proto::kiapi::common::{
    commands::{
        BoundingBoxMode, CloseDocument, CreateDocument, CreateItems, CreateItemsResponse,
        DeleteItems, DeleteItemsResponse, DocumentModifiedState, GetBoundingBox,
        GetBoundingBoxResponse, GetDocumentModifiedState, GetDocumentModifiedStateResponse,
        GetItems, GetItemsById, GetItemsResponse, GetOpenDocuments, GetOpenDocumentsResponse,
        GetPageSettings, ItemDeletionStatus, ItemStatus, ItemStatusCode, OpenDocument,
        OpenDocumentResponse, RevertDocument, SaveDocument, UpdateItems, UpdateItemsResponse,
    },
    types::{
        Box2, DocumentSpecifier, DocumentType, ItemHeader, ItemRequestStatus, KiCadObjectType,
        Kiid, PageSettings,
    },
};

use crate::{Client, Error, Result};

impl Client {
    /// Opens an existing schematic or PCB document in headless mode.
    pub fn open_document(&mut self, path: &str, kind: DocumentType) -> Result<DocumentSpecifier> {
        let reply: OpenDocumentResponse = self.request(&OpenDocument {
            path: path.to_owned(),
            r#type: kind as i32,
        })?;
        reply
            .document
            .ok_or_else(|| Error::Response("missing document in OpenDocumentResponse".into()))
    }

    /// Creates a new in-memory schematic or PCB document in headless mode.
    ///
    /// Call [`Client::save_document`] to persist the created document to disk.
    pub fn create_document(&mut self, path: &str, kind: DocumentType) -> Result<DocumentSpecifier> {
        let reply: OpenDocumentResponse = self.request(&CreateDocument {
            path: path.to_owned(),
            r#type: kind as i32,
        })?;
        reply
            .document
            .ok_or_else(|| Error::Response("missing document in OpenDocumentResponse".into()))
    }

    /// Closes an open document.
    pub fn close_document(&mut self, document: &DocumentSpecifier) -> Result<()> {
        self.request(&CloseDocument {
            document: Some(document.clone()),
        })
    }

    /// Saves an open document to its original path on disk.
    pub fn save_document(&mut self, document: &DocumentSpecifier) -> Result<()> {
        self.request(&SaveDocument {
            document: Some(document.clone()),
        })
    }

    /// Reverts an open document to its last saved state on disk.
    pub fn revert_document(&mut self, document: &DocumentSpecifier) -> Result<()> {
        self.request(&RevertDocument {
            document: Some(document.clone()),
        })
    }

    /// Lists all open documents of the given [`DocumentType`].
    pub fn open_documents(&mut self, kind: DocumentType) -> Result<Vec<DocumentSpecifier>> {
        let reply: GetOpenDocumentsResponse = self.request(&GetOpenDocuments {
            r#type: kind as i32,
        })?;
        Ok(reply.documents)
    }

    /// Returns `Ok(Some(true))` if the document has unsaved modifications,
    /// `Ok(Some(false))` if unmodified, or `Ok(None)` if KiCad reports
    /// `DMS_UNKNOWN`.
    pub fn is_document_modified(&mut self, document: &DocumentSpecifier) -> Result<Option<bool>> {
        let reply: GetDocumentModifiedStateResponse = self.request(&GetDocumentModifiedState {
            document: Some(document.clone()),
        })?;
        match reply.state() {
            DocumentModifiedState::DmsModified => Ok(Some(true)),
            DocumentModifiedState::DmsUnmodified => Ok(Some(false)),
            DocumentModifiedState::DmsUnknown => Ok(None),
        }
    }

    /// Retrieves items from `document`, optionally filtered by `types`.
    /// Passing an empty slice retrieves all valid item types for the document.
    pub fn get_items(
        &mut self,
        document: &DocumentSpecifier,
        types: &[KiCadObjectType],
    ) -> Result<Vec<Any>> {
        let reply: GetItemsResponse = self.request(&GetItems {
            header: Some(item_header(document)),
            types: types.iter().map(|t| *t as i32).collect(),
        })?;
        ensure_item_status("GetItems", reply.status())?;
        Ok(reply.items)
    }

    /// Retrieves specific items from `document` by their [`Kiid`]s.
    pub fn get_items_by_id(
        &mut self,
        document: &DocumentSpecifier,
        ids: &[Kiid],
    ) -> Result<Vec<Any>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let reply: GetItemsResponse = self.request(&GetItemsById {
            header: Some(item_header(document)),
            items: ids.to_vec(),
        })?;
        ensure_item_status("GetItemsById", reply.status())?;
        Ok(reply.items)
    }

    /// Queries KiCad's item-only bounding boxes in document coordinates.
    /// Each distinct requested UUID must have exactly one box. Missing or
    /// inconsistent results return [`Error::Response`] without partial data.
    pub fn item_bounding_boxes(
        &mut self,
        document: &DocumentSpecifier,
        items: &[Kiid],
    ) -> Result<HashMap<String, Box2>> {
        if items.is_empty() {
            return Ok(HashMap::new());
        }
        let reply: GetBoundingBoxResponse = self.request(&GetBoundingBox {
            header: Some(item_header(document)),
            items: items.to_vec(),
            mode: BoundingBoxMode::BbmItemOnly as i32,
        })?;
        indexed_geometry("GetBoundingBox", items, reply.items, reply.boxes)
    }

    /// Reads the page size, orientation, and drawing sheet settings for
    /// `document`.
    pub fn page_settings(&mut self, document: &DocumentSpecifier) -> Result<PageSettings> {
        self.request(&GetPageSettings {
            document: Some(document.clone()),
        })
    }

    /// Creates one or more items on `document` in a single batch IPC request.
    ///
    /// Returns the created item payloads as returned by KiCad (including
    /// freshly assigned UUIDs). KiCad reports status per item rather than
    /// rolling back the entire batch: if any item status is not `ISC_OK`, this
    /// returns the first [`Error::ItemStatus`] error and callers must inspect
    /// document state before retrying.
    pub fn create_items(
        &mut self,
        document: &DocumentSpecifier,
        items: Vec<Any>,
        container: Option<Kiid>,
    ) -> Result<Vec<Any>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let reply: CreateItemsResponse = self.request(&CreateItems {
            header: Some(item_header(document)),
            items,
            container,
        })?;
        ensure_item_status("CreateItems", reply.status())?;

        let mut created = Vec::with_capacity(reply.created_items.len());
        for (idx, result) in reply.created_items.into_iter().enumerate() {
            created.push(extract_item_result(
                "CreateItems",
                idx,
                result.status,
                result.item,
            )?);
        }
        Ok(created)
    }

    /// Updates one or more existing items on `document` matched by their UUID
    /// in a single batch IPC request.
    ///
    /// Returns one updated payload per request. A single refusal returns
    /// [`Error::ItemStatus`]. For mixed results or a reply count mismatch,
    /// [`Error::UpdateBatch`] preserves every available status. Successful
    /// edits can persist even on failure. Recheck all items before retrying.
    pub fn update_items(
        &mut self,
        document: &DocumentSpecifier,
        items: Vec<Any>,
    ) -> Result<Vec<Any>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let expected = items.len();
        let reply: UpdateItemsResponse = self.request(&UpdateItems {
            header: Some(item_header(document)),
            items,
        })?;
        updated_items(expected, reply)
    }

    /// Deletes items identified by `item_ids` from `document` in a single
    /// batch IPC request.
    ///
    /// KiCad reports deletion status per item rather than rolling back the
    /// entire batch: if any entry is not `IDS_OK`, this returns the first
    /// [`Error::ItemDeletion`] error and callers must inspect document state
    /// before retrying.
    pub fn delete_items(
        &mut self,
        document: &DocumentSpecifier,
        item_ids: Vec<Kiid>,
    ) -> Result<()> {
        if item_ids.is_empty() {
            return Ok(());
        }
        let reply: DeleteItemsResponse = self.request(&DeleteItems {
            header: Some(item_header(document)),
            item_ids,
        })?;
        ensure_item_status("DeleteItems", reply.status())?;
        for entry in &reply.deleted_items {
            if entry.status() != ItemDeletionStatus::IdsOk {
                let id = entry
                    .id
                    .as_ref()
                    .map(|k| k.value.as_str())
                    .unwrap_or("<unknown>")
                    .to_owned();
                return Err(Error::ItemDeletion {
                    id,
                    status: entry.status(),
                });
            }
        }
        Ok(())
    }
}

fn updated_items(expected: usize, reply: UpdateItemsResponse) -> Result<Vec<Any>> {
    let status = reply.status();
    if reply.updated_items.is_empty() {
        ensure_item_status("UpdateItems", status)?;
    }
    let results = reply.updated_items;
    if status != ItemRequestStatus::IrsOk
        || results.len() != expected
        || (expected > 1
            && results.iter().any(|entry| {
                entry.item.is_none()
                    || entry
                        .status
                        .as_ref()
                        .is_none_or(|s| s.code() != ItemStatusCode::IscOk)
            }))
    {
        return Err(Error::UpdateBatch {
            status,
            expected,
            results,
        });
    }
    results
        .into_iter()
        .enumerate()
        .map(|(idx, result)| extract_item_result("UpdateItems", idx, result.status, result.item))
        .collect()
}

/// IPC replies associate geometry with the returned IDs, not request order.
pub(crate) fn indexed_geometry<T>(
    operation: &str,
    requested: &[Kiid],
    ids: Vec<Kiid>,
    shapes: Vec<T>,
) -> Result<HashMap<String, T>> {
    if ids.len() != shapes.len() || ids.len() != requested.len() {
        return Err(Error::Response(format!(
            "{operation} returned inconsistent item and geometry counts"
        )));
    }
    let mut expected: HashSet<_> = requested.iter().map(|id| id.value.as_str()).collect();
    if ids.iter().any(|id| !expected.remove(id.value.as_str())) {
        return Err(Error::Response(format!(
            "{operation} returned mismatched item IDs"
        )));
    }
    Ok(ids.into_iter().map(|id| id.value).zip(shapes).collect())
}

pub(crate) fn item_header(document: &DocumentSpecifier) -> ItemHeader {
    ItemHeader {
        document: Some(document.clone()),
        ..Default::default()
    }
}

pub(crate) fn ensure_item_status(operation: &'static str, status: ItemRequestStatus) -> Result<()> {
    if status != ItemRequestStatus::IrsOk {
        return Err(Error::ItemRequest { operation, status });
    }
    Ok(())
}

pub(crate) fn extract_item_result(
    operation: &'static str,
    index: usize,
    status: Option<ItemStatus>,
    item: Option<Any>,
) -> Result<Any> {
    match status {
        Some(st) if st.code() == ItemStatusCode::IscOk => item.ok_or_else(|| {
            Error::Response(format!(
                "{operation} item #{index} returned ISC_OK without payload"
            ))
        }),
        Some(st) => Err(Error::ItemStatus {
            operation,
            index,
            code: st.code(),
            message: st.error_message,
        }),
        None => Err(Error::Response(format!(
            "{operation} item #{index} missing status"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_batch_preserves_later_successes_and_rejects_missing_replies() {
        use proto::kiapi::common::commands::ItemUpdateResult;
        let mut reply = UpdateItemsResponse {
            status: ItemRequestStatus::IrsOk.into(),
            updated_items: vec![ItemUpdateResult {
                status: Some(ItemStatus {
                    code: ItemStatusCode::IscOk.into(),
                    ..Default::default()
                }),
                item: Some(Any::default()),
            }],
            ..Default::default()
        };
        assert!(matches!(
            updated_items(2, reply.clone()),
            Err(Error::UpdateBatch { expected: 2, .. })
        ));
        reply.updated_items.insert(
            0,
            ItemUpdateResult {
                status: Some(ItemStatus {
                    code: ItemStatusCode::IscInvalidType.into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let Err(Error::UpdateBatch { results, .. }) = updated_items(2, reply.clone()) else {
            panic!("partial update must retain the full reply")
        };
        assert_eq!(results, reply.updated_items);
    }

    #[test]
    fn geometry_follows_returned_ids_and_rejects_partial_or_mismatched_replies() {
        let ids = ["a", "b"].map(|value| Kiid {
            value: value.into(),
        });
        let result = |reply, shapes| indexed_geometry("GetBoundingBox", &ids, reply, shapes);
        let reversed = ids.iter().rev().cloned().collect();
        let map = result(reversed, vec![2, 1]).expect("complete reordered response");
        assert_eq!(map["a"], 1);
        assert!(result(ids.to_vec(), vec![1]).is_err());
        assert!(result(vec![ids[0].clone(); 2], vec![1, 2]).is_err());
        assert!(result(vec![ids[0].clone(), Kiid::default()], vec![1, 2]).is_err());
        let repeated = vec![ids[0].clone(); 2];
        assert!(indexed_geometry("GetBoundingBox", &repeated, ids.to_vec(), vec![1, 2]).is_err());
    }
}
