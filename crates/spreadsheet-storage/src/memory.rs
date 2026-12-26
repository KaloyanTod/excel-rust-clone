//! Asynchronous in-memory implementation of the storage command contract.
//!
//! This backend is intentionally useful for controller and event-loop tests:
//! it preserves command ordering and completion payloads without touching disk.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use spreadsheet_core::{ChunkKey, ChunkTotals, DecodedChunk};

use crate::{
    ChunkWriteAcknowledgement, LoadResult, LoadedBatch, LoadedChunk, OpenResult, OpenedWorkbook,
    StorageCommand, StorageError, StorageEvent, StoragePort, StorageSubmitError, WriteResult,
};

/// Failure and delay controls for deterministic controller tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MemoryStorageOptions {
    /// Time spent on the worker before each command is completed.
    pub command_delay: Duration,
    /// Makes every explicit durability barrier return a transaction error.
    pub fail_flush: bool,
}

/// A command sender paired with a dedicated in-memory worker thread.
pub struct MemoryStorage {
    sender: Sender<StorageCommand>,
    worker: Option<JoinHandle<()>>,
}

impl MemoryStorage {
    /// Starts an empty in-memory workbook and emits completions through `on_event`.
    pub fn spawn<F>(on_event: F) -> Result<Self, StorageError>
    where
        F: Fn(StorageEvent) + Send + 'static,
    {
        Self::spawn_with_delay(Duration::ZERO, on_event)
    }

    /// Starts a backend that delays command execution on its worker thread.
    ///
    /// This is useful for proving that controllers never wait for storage.
    pub fn spawn_with_delay<F>(delay: Duration, on_event: F) -> Result<Self, StorageError>
    where
        F: Fn(StorageEvent) + Send + 'static,
    {
        Self::spawn_with_options(
            MemoryStorageOptions {
                command_delay: delay,
                fail_flush: false,
            },
            on_event,
        )
    }

    /// Starts an in-memory worker with deterministic delay/failure injection.
    pub fn spawn_with_options<F>(
        options: MemoryStorageOptions,
        on_event: F,
    ) -> Result<Self, StorageError>
    where
        F: Fn(StorageEvent) + Send + 'static,
    {
        let (sender, receiver) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("spreadsheet-memory-storage".to_owned())
            .spawn(move || {
                let mut chunks = HashMap::<ChunkKey, Arc<DecodedChunk>>::new();
                let mut metadata = None;
                while let Ok(command) = receiver.recv() {
                    if !options.command_delay.is_zero() {
                        thread::sleep(options.command_delay);
                    }
                    match command {
                        StorageCommand::Open { .. } => {
                            on_event(StorageEvent::Opened(Box::new(OpenResult {
                                result: Ok(OpenedWorkbook {
                                    metadata: metadata.clone(),
                                    allocated_chunks: chunks.keys().copied().collect(),
                                    chunk_summaries: chunks
                                        .iter()
                                        .filter_map(|(key, chunk)| {
                                            chunk.summary().map(|summary| (*key, summary))
                                        })
                                        .collect(),
                                    chunk_totals: chunks
                                        .iter()
                                        .map(|(key, chunk)| (*key, ChunkTotals::of(chunk)))
                                        .collect(),
                                }),
                            })));
                        }
                        StorageCommand::LoadChunks {
                            request_id,
                            view_epoch,
                            keys,
                        } => {
                            let mut seen = HashSet::with_capacity(keys.len());
                            let loaded = keys
                                .into_iter()
                                .filter(|key| seen.insert(*key))
                                .map(|key| LoadedChunk {
                                    key,
                                    data: chunks.get(&key).cloned(),
                                })
                                .collect();
                            on_event(StorageEvent::ChunksLoaded(LoadResult {
                                request_id,
                                view_epoch,
                                result: Ok(LoadedBatch {
                                    chunks: loaded,
                                    unreadable: Vec::new(),
                                }),
                            }));
                        }
                        StorageCommand::WriteChunks {
                            request_id,
                            chunks: snapshots,
                            metadata: metadata_snapshot,
                        } => {
                            let metadata_generation = metadata_snapshot
                                .as_ref()
                                .map(|snapshot| snapshot.generation);
                            let mut acknowledgements = Vec::with_capacity(snapshots.len());
                            for snapshot in snapshots {
                                let deleted = snapshot.data.is_empty();
                                acknowledgements.push(ChunkWriteAcknowledgement {
                                    key: snapshot.key,
                                    generation: snapshot.generation,
                                    deleted,
                                });
                                if deleted {
                                    chunks.remove(&snapshot.key);
                                } else {
                                    chunks.insert(snapshot.key, Arc::clone(&snapshot.data));
                                }
                            }
                            if let Some(mut snapshot) = metadata_snapshot {
                                snapshot.generation = 0;
                                metadata = Some(snapshot);
                            }
                            on_event(StorageEvent::ChunksWritten(WriteResult {
                                request_id,
                                chunks: acknowledgements,
                                metadata_generation,
                                result: Ok(()),
                            }));
                        }
                        StorageCommand::Flush { flush_id } => {
                            on_event(StorageEvent::Flushed {
                                flush_id,
                                result: if options.fail_flush {
                                    Err(StorageError::Transaction(
                                        "injected memory-backend flush failure".to_owned(),
                                    ))
                                } else {
                                    Ok(())
                                },
                            });
                        }
                        StorageCommand::Shutdown => {
                            break;
                        }
                    }
                }
                on_event(StorageEvent::WorkerStopped);
            })
            .map_err(|error| StorageError::Open(error.to_string()))?;
        Ok(Self {
            sender,
            worker: Some(worker),
        })
    }

    /// Sends explicit shutdown and joins the worker thread.
    pub fn shutdown(mut self) -> Result<(), StorageError> {
        let submitted = self
            .sender
            .send(StorageCommand::Shutdown)
            .map_err(|_| StorageError::WorkerDisconnected);
        let joined = self.join_worker();
        submitted.and(joined)
    }

    /// Waits for the worker thread; does nothing the second time.
    fn join_worker(&mut self) -> Result<(), StorageError> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        worker.join().map_err(|_| StorageError::WorkerDisconnected)
    }
}

impl StoragePort for MemoryStorage {
    fn submit(&self, command: StorageCommand) -> Result<(), StorageSubmitError> {
        self.sender
            .send(command)
            .map_err(|_| StorageSubmitError::WorkerDisconnected)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        sync::mpsc,
        time::{Duration, Instant},
    };

    use spreadsheet_core::{
        Cell, CellValue, ChunkKey, ChunkWriteSnapshot, DecodedChunk, LocalCellPosition,
    };

    use super::MemoryStorage;
    use crate::{StorageCommand, StorageEvent, StoragePort};

    #[test]
    fn memory_backend_obeys_write_load_delete_flush_order() {
        let (events, completions) = mpsc::channel();
        let storage = MemoryStorage::spawn(move |event| {
            let _ = events.send(event);
        })
        .expect("memory worker starts");
        storage
            .submit(StorageCommand::Open {
                path: "ignored.memory".into(),
            })
            .expect("open submits");
        assert!(matches!(
            completions.recv_timeout(Duration::from_secs(2)),
            Ok(StorageEvent::Opened(_))
        ));

        let key = ChunkKey::new(2, 3);
        let mut chunk = DecodedChunk::default();
        let _ = chunk.set_cell(
            LocalCellPosition::new(4, 5),
            Cell::new(CellValue::Text("persist me".to_owned())),
        );
        storage
            .submit(StorageCommand::WriteChunks {
                request_id: 10,
                chunks: vec![ChunkWriteSnapshot {
                    key,
                    generation: 7,
                    data: Arc::new(chunk.clone()),
                }],
                metadata: None,
            })
            .expect("write submits");
        assert!(matches!(
            completions.recv_timeout(Duration::from_secs(2)),
            Ok(StorageEvent::ChunksWritten(result))
                if result.request_id == 10 && result.result.is_ok()
        ));

        storage
            .submit(StorageCommand::LoadChunks {
                request_id: 11,
                view_epoch: 42,
                keys: vec![key, key],
            })
            .expect("load submits");
        match completions.recv_timeout(Duration::from_secs(2)) {
            Ok(StorageEvent::ChunksLoaded(result)) => {
                let loaded = result.result.expect("load succeeds").chunks;
                assert_eq!(result.request_id, 11);
                assert_eq!(result.view_epoch, 42);
                assert_eq!(loaded.len(), 1);
                assert_eq!(loaded[0].data.as_deref(), Some(&chunk));
            }
            other => panic!("unexpected completion: {other:?}"),
        }

        storage
            .submit(StorageCommand::WriteChunks {
                request_id: 12,
                chunks: vec![ChunkWriteSnapshot {
                    key,
                    generation: 8,
                    data: Arc::new(DecodedChunk::default()),
                }],
                metadata: None,
            })
            .expect("delete submits");
        let _ = completions
            .recv_timeout(Duration::from_secs(2))
            .expect("delete completes");
        storage
            .submit(StorageCommand::Flush { flush_id: 13 })
            .expect("flush submits");
        assert!(matches!(
            completions.recv_timeout(Duration::from_secs(2)),
            Ok(StorageEvent::Flushed {
                flush_id: 13,
                result: Ok(())
            })
        ));

        storage.shutdown().expect("worker shuts down");
        assert!(matches!(
            completions.recv_timeout(Duration::from_secs(2)),
            Ok(StorageEvent::WorkerStopped)
        ));
    }

    #[test]
    fn delayed_backend_submission_remains_non_blocking() {
        let delay = Duration::from_millis(150);
        let (events, completions) = mpsc::channel();
        let storage = MemoryStorage::spawn_with_delay(delay, move |event| {
            let _ = events.send(event);
        })
        .expect("memory worker starts");

        let started = Instant::now();
        storage
            .submit(StorageCommand::Open {
                path: "delayed.memory".into(),
            })
            .expect("open submits");
        assert!(started.elapsed() < delay);
        assert!(matches!(
            completions.recv_timeout(Duration::from_secs(2)),
            Ok(StorageEvent::Opened(_))
        ));
        storage.shutdown().expect("worker shuts down");
    }
}
