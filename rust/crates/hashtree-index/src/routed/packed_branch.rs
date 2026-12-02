//! Streaming packed branch writer (`PackedBranchWriter`) packing sorted `(key, value)` entries into bounded pages.

use std::sync::Arc;

use hashtree_core::Store;

use super::packed_page::{
    encode_packed_page, packed_page_entry_byte_length, PackedPageKind, PACKED_PAGE_HEADER_BYTES,
    PACKED_PAGE_MAX_BYTES, PACKED_PAGE_MAX_ENTRIES,
};
use super::page_router::{PageRouterSummary, PageRouterWriter};
use super::{compare_utf16, Result, RoutedError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedBranchSummary {
    pub router: PageRouterSummary,
    pub entry_count: u64,
}

pub struct PackedBranchWriter<S: Store> {
    page_kind: PackedPageKind,
    router: PageRouterWriter<S>,
    target_page_bytes: usize,
    page: Vec<(String, String)>,
    page_byte_length: usize,
    previous_key: Option<String>,
    entry_count: u64,
    page_count: u64,
}

impl<S: Store> PackedBranchWriter<S> {
    pub fn new(store: Arc<S>, page_kind: PackedPageKind, target_page_bytes: usize) -> Result<Self> {
        if target_page_bytes <= PACKED_PAGE_HEADER_BYTES
            || target_page_bytes > PACKED_PAGE_MAX_BYTES
        {
            return Err(RoutedError::Invalid(
                "packed branch target_page_bytes is out of range".into(),
            ));
        }
        Ok(Self {
            page_kind,
            router: PageRouterWriter::new(store, page_kind),
            target_page_bytes,
            page: Vec::new(),
            page_byte_length: PACKED_PAGE_HEADER_BYTES,
            previous_key: None,
            entry_count: 0,
            page_count: 0,
        })
    }

    pub async fn append(&mut self, key: String, value: String) -> Result<()> {
        let entry_bytes = packed_page_entry_byte_length(&key, &value)?;
        if let Some(prev) = &self.previous_key {
            if !compare_utf16(prev, &key).is_lt() {
                return Err(RoutedError::Invalid(format!(
                    "packed branch keys are duplicate or out of order near {key}"
                )));
            }
        }
        if !self.page.is_empty()
            && (self.page.len() == PACKED_PAGE_MAX_ENTRIES
                || self.page_byte_length + entry_bytes > self.target_page_bytes)
        {
            self.flush_page().await?;
        }
        if self.page_byte_length + entry_bytes > PACKED_PAGE_MAX_BYTES {
            return Err(RoutedError::Invalid(
                "packed branch entry cannot fit a packed page".into(),
            ));
        }
        self.previous_key = Some(key.clone());
        self.page.push((key, value));
        self.page_byte_length += entry_bytes;
        self.entry_count += 1;
        Ok(())
    }

    pub async fn finish(mut self) -> Result<Option<PackedBranchSummary>> {
        if self.entry_count == 0 {
            return Ok(None);
        }
        self.flush_page().await?;
        let router = self.router.finish().await?;
        if router.page_count != self.page_count {
            return Err(RoutedError::Invalid(
                "packed branch page count is inconsistent".into(),
            ));
        }
        Ok(Some(PackedBranchSummary {
            router,
            entry_count: self.entry_count,
        }))
    }

    async fn flush_page(&mut self) -> Result<()> {
        if self.page.is_empty() {
            return Ok(());
        }
        let bytes = encode_packed_page(self.page_kind, &self.page)?;
        debug_assert_eq!(bytes.len(), self.page_byte_length);
        let min_key = self.page[0].0.clone();
        let max_key = self.page.last().unwrap().0.clone();
        let entry_count = self.page.len();
        self.router
            .append_preencoded_page(bytes, min_key, max_key, entry_count)
            .await?;
        self.page.clear();
        self.page_byte_length = PACKED_PAGE_HEADER_BYTES;
        self.page_count += 1;
        Ok(())
    }
}
