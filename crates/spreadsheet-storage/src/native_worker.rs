//! Dedicated native worker that exclusively owns the synchronous redb handle.

use std::{
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
};

use spreadsheet_core::{ChunkShape, ChunkWriteSnapshot};

use crate::{
    ChunkWriteAcknowledgement, LoadResult, OpenResult, StorageCommand, StorageError, StorageEvent,
    StoragePort, StorageSubmitError, WriteResult, redb_backend::RedbBackend,
};

/// Cloneable non-blocking command sender for the native worker.
#[derive(Debug, Clone)]
pub struct NativeStorage {
    sender: Sender<StorageCommand>,
}

impl NativeStorage {
    /// Convenience for the normal desktop open/create flow.
    pub fn open(&self, path: impl Into<PathBuf>) -> Result<(), StorageSubmitError> {
        self.submit(StorageCommand::Open { path: path.into() })
    }
}

impl StoragePort for NativeStorage {
    fn submit(&self, command: StorageCommand) -> Result<(), StorageSubmitError> {
        self.sender
            .send(command)
            .map_err(|_| StorageSubmitError::WorkerDisconnected)
    }
}

/// Join authority for one native worker.
///
/// Shutdown is explicit: call [`Self::shutdown`] during orderly teardown. This
/// type deliberately has no `Drop` implementation that could block a UI thread.
#[derive(Debug)]
pub struct NativeWorkerHandle {
    sender: Sender<StorageCommand>,
    worker: JoinHandle<()>,
}

impl NativeWorkerHandle {
    /// Places shutdown behind every already-enqueued command, then joins.
    pub fn shutdown(self) -> Result<(), StorageError> {
        let submitted = self
            .sender
            .send(StorageCommand::Shutdown)
            .map_err(|_| StorageError::WorkerDisconnected);
        let joined = self.join();
        submitted.and(joined)
    }

    /// Joins after shutdown was submitted through another sender, or after
    /// every [`NativeStorage`] is gone; either way queued commands finish first.
    ///
    /// Calling this while a sender remains and no shutdown was submitted will
    /// block.
    pub fn join(self) -> Result<(), StorageError> {
        let Self { sender, worker } = self;
        // The worker waits for commands as long as any sender exists.
        drop(sender);
        worker.join().map_err(|_| StorageError::WorkerDisconnected)
    }
}

/// Starts a dedicated worker and returns its command port and join authority.
pub fn spawn_native_worker<F>(
    on_event: F,
) -> Result<(NativeStorage, NativeWorkerHandle), StorageError>
where
    F: Fn(StorageEvent) + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    let worker = thread::Builder::new()
        .name("spreadsheet-storage".to_owned())
        .spawn(move || run_worker(&receiver, &on_event))
        .map_err(|error| StorageError::Open(error.to_string()))?;
    Ok((
        NativeStorage {
            sender: sender.clone(),
        },
        NativeWorkerHandle { sender, worker },
    ))
}

/// Starts a native worker and immediately queues its initial open/create command.
pub fn spawn_native_worker_for_path<F>(
    path: impl AsRef<Path>,
    on_event: F,
) -> Result<(NativeStorage, NativeWorkerHandle), StorageError>
where
    F: Fn(StorageEvent) + Send + 'static,
{
    let (storage, handle) = spawn_native_worker(on_event)?;
    if storage.open(path.as_ref().to_path_buf()).is_err() {
        let _ = handle.shutdown();
        return Err(StorageError::WorkerDisconnected);
    }
    Ok((storage, handle))
}

/// Runs the worker and reports [`StorageEvent::WorkerStopped`] however it ends.
fn run_worker<F>(receiver: &Receiver<StorageCommand>, on_event: &F)
where
    F: Fn(StorageEvent),
{
    // `WorkerStopped` means the native database owner has actually released
    // the handle, so an immediate reopen cannot race the previous owner. The
    // loop therefore owns the database. After a panic it must be dropped by
    // the unwind itself: only then does redb leave the file marked for repair
    // instead of committing state the panic may have interrupted.
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| worker_loop(receiver, on_event)));
    on_event(StorageEvent::WorkerStopped);
    if let Err(payload) = outcome {
        // Joining still reports the failure.
        panic::resume_unwind(payload);
    }
}

/// Handles commands one after the other until it is told to stop or every
/// sender is gone. The database lives only here, on this thread.
fn worker_loop<F>(receiver: &Receiver<StorageCommand>, on_event: &F)
where
    F: Fn(StorageEvent),
{
    let mut backend = None::<RedbBackend>;
    let mut chunk_shape = ChunkShape::default();
    let mut has_persisted_metadata = false;

    while let Ok(command) = receiver.recv() {
        match command {
            StorageCommand::Open { path } => {
                backend = None;
                chunk_shape = ChunkShape::default();
                has_persisted_metadata = false;
                let result = RedbBackend::open(&path).and_then(|candidate| {
                    let opened = candidate.open_workbook()?;
                    chunk_shape = opened
                        .metadata
                        .as_ref()
                        .map_or_else(ChunkShape::default, |metadata| metadata.chunk_shape);
                    has_persisted_metadata = opened.metadata.is_some();
                    backend = Some(candidate);
                    Ok(opened)
                });
                on_event(StorageEvent::Opened(Box::new(OpenResult { result })));
            }
            StorageCommand::LoadChunks {
                request_id,
                view_epoch,
                keys,
            } => {
                let span = tracing::debug_span!(
                    "storage_load",
                    request_id,
                    view_epoch,
                    requested_chunks = keys.len()
                );
                let _entered = span.enter();
                let result = backend
                    .as_ref()
                    .ok_or_else(workbook_not_open)
                    .and_then(|store| store.load_chunks(&keys, chunk_shape));
                on_event(StorageEvent::ChunksLoaded(LoadResult {
                    request_id,
                    view_epoch,
                    result,
                }));
            }
            StorageCommand::WriteChunks {
                request_id,
                chunks,
                metadata,
            } => {
                let span = tracing::debug_span!(
                    "storage_write",
                    request_id,
                    chunks = chunks.len(),
                    metadata_generation =
                        metadata.as_ref().map_or(0, |snapshot| snapshot.generation)
                );
                let _entered = span.enter();
                let attempted = attempted_acknowledgements(&chunks);
                let metadata_generation = metadata.as_ref().map(|snapshot| snapshot.generation);
                let requested_shape = metadata
                    .as_ref()
                    .map_or(chunk_shape, |snapshot| snapshot.chunk_shape);
                let result = if has_persisted_metadata && requested_shape != chunk_shape {
                    Err(StorageError::Codec(format!(
                        "persisted chunk shape {chunk_shape:?} cannot be changed to {requested_shape:?} without migration"
                    )))
                } else {
                    backend
                        .as_ref()
                        .ok_or_else(workbook_not_open)
                        .and_then(|store| {
                            store.write_chunks(&chunks, metadata.as_ref(), requested_shape)
                        })
                };
                match result {
                    Ok(acknowledgements) => {
                        if metadata.is_some() {
                            chunk_shape = requested_shape;
                            has_persisted_metadata = true;
                        }
                        on_event(StorageEvent::ChunksWritten(WriteResult {
                            request_id,
                            chunks: acknowledgements,
                            metadata_generation,
                            result: Ok(()),
                        }));
                    }
                    Err(error) => on_event(StorageEvent::ChunksWritten(WriteResult {
                        request_id,
                        chunks: attempted,
                        metadata_generation,
                        result: Err(error),
                    })),
                }
            }
            StorageCommand::Flush { flush_id } => {
                let result = backend
                    .as_ref()
                    .ok_or_else(workbook_not_open)
                    .and_then(RedbBackend::flush);
                on_event(StorageEvent::Flushed { flush_id, result });
            }
            StorageCommand::Shutdown => break,
        }
    }
}

/// What a write tried to save, for reporting its failure.
fn attempted_acknowledgements(snapshots: &[ChunkWriteSnapshot]) -> Vec<ChunkWriteAcknowledgement> {
    snapshots
        .iter()
        .map(|snapshot| ChunkWriteAcknowledgement {
            key: snapshot.key,
            generation: snapshot.generation,
            deleted: snapshot.data.is_empty(),
        })
        .collect()
}

/// The error for commands sent before a successful open.
fn workbook_not_open() -> StorageError {
    StorageError::Open("workbook is not open".to_owned())
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, sync::mpsc, time::Duration};

    use spreadsheet_core::{
        Cell, CellPosition, CellValue, ChunkKey, ChunkShape, ChunkWriteSnapshot, DecodedChunk,
        LocalCellPosition,
    };
    use tempfile::tempdir;

    use super::{spawn_native_worker, spawn_native_worker_for_path};
    use crate::{
        StorageCommand, StorageError, StorageEvent, StoragePort, WorkbookMetadataSnapshot,
    };

    fn metadata() -> WorkbookMetadataSnapshot {
        WorkbookMetadataSnapshot {
            chunk_shape: ChunkShape::default(),
            active_cell: CellPosition::new(5_000_000, 12),
            populated_cell_count: 1,
            default_row_height: 20.0,
            default_column_width: 96.0,
            row_height_overrides: vec![(5_000_000, 27.0)],
            column_width_overrides: vec![(12, 150.0)],
            row_layout: spreadsheet_core::AxisMap::identity(spreadsheet_core::SHEET_ROWS).layout(),
            column_layout: spreadsheet_core::AxisMap::identity(spreadsheet_core::SHEET_COLUMNS)
                .layout(),
            detached_rows: Vec::new(),
            detached_columns: Vec::new(),
            generation: 9,
        }
    }

    fn chunk() -> DecodedChunk {
        let mut chunk = DecodedChunk::default();
        let _ = chunk.set_cell(
            LocalCellPosition::new(2, 3),
            Cell::new(CellValue::Text("from worker".to_owned())),
        );
        chunk
    }

    #[test]
    fn worker_opens_writes_loads_flushes_and_reopens() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("workbook.redb");
        let key = ChunkKey::new(1_220, 0);
        let expected_chunk = chunk();
        let (events, completions) = mpsc::channel();
        let (storage, handle) = spawn_native_worker_for_path(&path, move |event| {
            let _ = events.send(event);
        })
        .expect("worker starts");
        assert!(matches!(
            completions.recv_timeout(Duration::from_secs(5)),
            Ok(StorageEvent::Opened(result)) if result.result.is_ok()
        ));

        storage
            .submit(StorageCommand::WriteChunks {
                request_id: 1,
                chunks: vec![ChunkWriteSnapshot {
                    key,
                    generation: 4,
                    data: Arc::new(expected_chunk.clone()),
                }],
                metadata: Some(metadata()),
            })
            .expect("write submits");
        assert!(matches!(
            completions.recv_timeout(Duration::from_secs(5)),
            Ok(StorageEvent::ChunksWritten(result))
                if result.request_id == 1 && result.result.is_ok()
        ));
        storage
            .submit(StorageCommand::LoadChunks {
                request_id: 2,
                view_epoch: 99,
                keys: vec![key],
            })
            .expect("load submits");
        match completions.recv_timeout(Duration::from_secs(5)) {
            Ok(StorageEvent::ChunksLoaded(result)) => {
                assert_eq!(result.request_id, 2);
                assert_eq!(result.view_epoch, 99);
                assert_eq!(
                    result.result.expect("load succeeds").chunks[0]
                        .data
                        .as_deref(),
                    Some(&expected_chunk)
                );
            }
            other => panic!("unexpected completion: {other:?}"),
        }
        storage
            .submit(StorageCommand::Flush { flush_id: 3 })
            .expect("flush submits");
        assert!(matches!(
            completions.recv_timeout(Duration::from_secs(5)),
            Ok(StorageEvent::Flushed {
                flush_id: 3,
                result: Ok(())
            })
        ));
        handle.shutdown().expect("worker shuts down");
        assert!(matches!(
            completions.recv_timeout(Duration::from_secs(5)),
            Ok(StorageEvent::WorkerStopped)
        ));

        let (events, reopened_events) = mpsc::channel();
        let (reopened, reopened_handle) = spawn_native_worker(move |event| {
            let _ = events.send(event);
        })
        .expect("second worker starts");
        reopened.open(path).expect("reopen submits");
        match reopened_events.recv_timeout(Duration::from_secs(5)) {
            Ok(StorageEvent::Opened(result)) => {
                let opened = result.result.expect("reopen succeeds");
                let mut expected_metadata = metadata();
                expected_metadata.generation = 0;
                assert_eq!(opened.metadata, Some(expected_metadata));
                assert!(opened.allocated_chunks.contains(&key));
            }
            other => panic!("unexpected completion: {other:?}"),
        }
        reopened_handle
            .shutdown()
            .expect("second worker shuts down");
    }

    #[test]
    fn commands_before_open_fail_without_hanging_and_disconnect_is_reported() {
        let caller_thread = std::thread::current().id();
        let (events, completions) = mpsc::channel();
        let (storage, handle) = spawn_native_worker(move |event| {
            let _ = events.send((std::thread::current().id(), event));
        })
        .expect("worker starts");
        storage
            .submit(StorageCommand::Flush { flush_id: 5 })
            .expect("flush submits");
        assert!(matches!(
            completions.recv_timeout(Duration::from_secs(5)),
            Ok((worker_thread, StorageEvent::Flushed {
                flush_id: 5,
                result: Err(_)
            })) if worker_thread != caller_thread
        ));
        handle.shutdown().expect("worker shuts down");
        assert!(
            storage
                .submit(StorageCommand::Flush { flush_id: 6 })
                .is_err()
        );
    }

    #[test]
    fn a_panicking_worker_releases_the_file_reports_stopped_and_fails_its_join() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("workbook.redb");
        let (events, completions) = mpsc::channel();
        let (storage, handle) = spawn_native_worker_for_path(&path, move |event| {
            assert!(
                !matches!(event, StorageEvent::Flushed { .. }),
                "injected worker panic"
            );
            let _ = events.send(event);
        })
        .expect("worker starts");
        assert!(matches!(
            completions.recv_timeout(Duration::from_secs(5)),
            Ok(StorageEvent::Opened(result)) if result.result.is_ok()
        ));
        storage
            .submit(StorageCommand::Flush { flush_id: 1 })
            .expect("flush submits");
        let stopped = completions.recv_timeout(Duration::from_secs(5));
        assert!(
            matches!(stopped, Ok(StorageEvent::WorkerStopped)),
            "expected WorkerStopped, got {stopped:?}"
        );

        // Reopened before joining: the event alone promises the release.
        let (events, reopened_events) = mpsc::channel();
        let (_reopened, reopened_handle) = spawn_native_worker_for_path(&path, move |event| {
            let _ = events.send(event);
        })
        .expect("second worker starts");
        assert!(matches!(
            reopened_events.recv_timeout(Duration::from_secs(5)),
            Ok(StorageEvent::Opened(result)) if result.result.is_ok()
        ));
        reopened_handle
            .shutdown()
            .expect("second worker shuts down");
        assert_eq!(handle.join(), Err(StorageError::WorkerDisconnected));
    }

    #[test]
    fn joining_after_every_port_is_gone_finishes_queued_commands() {
        let (events, completions) = mpsc::channel();
        let (storage, handle) = spawn_native_worker(move |event| {
            let _ = events.send(event);
        })
        .expect("worker starts");
        storage
            .submit(StorageCommand::Flush { flush_id: 7 })
            .expect("flush submits");
        // No shutdown was sent: the engine that owned the port is gone.
        drop(storage);
        let (joined_sender, joined) = mpsc::channel();
        let _ = std::thread::spawn(move || joined_sender.send(handle.join()));
        assert_eq!(
            joined.recv_timeout(Duration::from_secs(5)),
            Ok(Ok(())),
            "the join must not keep the worker waiting for commands"
        );
        assert!(matches!(
            completions.try_recv(),
            Ok(StorageEvent::Flushed { flush_id: 7, .. })
        ));
        assert!(matches!(
            completions.try_recv(),
            Ok(StorageEvent::WorkerStopped)
        ));
    }
}
