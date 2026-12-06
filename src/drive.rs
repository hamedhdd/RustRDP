use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ironrdp::core::impl_as_any;
use ironrdp::pdu::{encode_err, PduResult};
use ironrdp::rdpdr::pdu::efs::{
    Boolean, ClientDriveQueryDirectoryResponse, ClientDriveQueryInformationResponse,
    ClientDriveQueryVolumeInformationResponse, ClientDriveSetInformationResponse,
    CreateDisposition, CreateOptions, DeviceCloseRequest, DeviceCloseResponse,
    DeviceControlRequest, DeviceControlResponse, DeviceCreateRequest, DeviceCreateResponse,
    DeviceIoRequest, DeviceIoResponse, DeviceReadRequest, DeviceReadResponse, DeviceWriteRequest,
    DeviceWriteResponse, FileAttributeTagInformation, FileAttributes, FileBasicInformation,
    FileBothDirectoryInformation, FileInformationClass, FileInformationClassLevel,
    FileStandardInformation, FileSystemAttributes, FileSystemInformationClass,
    FileSystemInformationClassLevel, FileFsAttributeInformation, FileFsFullSizeInformation,
    FileFsVolumeInformation, Information, NtStatus, ServerDeviceAnnounceResponse,
    ServerDriveIoRequest, ServerDriveQueryDirectoryRequest, ServerDriveQueryInformationRequest,
    ServerDriveQueryVolumeInformationRequest, ServerDriveSetInformationRequest,
};
use ironrdp::rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp::rdpdr::pdu::RdpdrPdu;
use ironrdp::rdpdr::RdpdrBackend;
use ironrdp::svc::SvcMessage;
use tracing::{debug, warn};

/// Cross-platform pure-Rust RDPDR drive backend exposing a single sandboxed local folder
/// to the remote RDP session via `std::fs`.
#[derive(Debug)]
pub struct LocalDriveBackend {
    root: PathBuf,
    next_file_id: u32,
    open_files: HashMap<u32, OpenEntry>,
}

#[derive(Debug)]
struct OpenEntry {
    path: PathBuf,
    file: Option<File>,
    dir_entries: Option<Vec<PathBuf>>,
    dir_cursor: usize,
}

impl LocalDriveBackend {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            next_file_id: 1,
            open_files: HashMap::new(),
        }
    }

    /// Safely resolves an RDP relative path (e.g. `\subdir\file.txt`) under `self.root`,
    /// rejecting any path traversal (`..`).
    fn resolve_path(&self, rdp_path: &str) -> Option<PathBuf> {
        resolve_under_root(&self.root, rdp_path)
    }

    fn alloc_file_id(&mut self) -> u32 {
        let id = self.next_file_id;
        self.next_file_id = self.next_file_id.wrapping_add(1).max(1);
        id
    }

    fn handle_create(&mut self, req: DeviceCreateRequest) -> PduResult<Vec<SvcMessage>> {
        let file_id = self.alloc_file_id();
        let Some(path) = self.resolve_path(&req.path) else {
            return create_error(req.device_io_request, file_id, NtStatus::ACCESS_DENIED);
        };

        let wants_dir =
            req.create_options.bits() & CreateOptions::FILE_DIRECTORY_FILE.bits() != 0;
        let wants_non_dir =
            req.create_options.bits() & CreateOptions::FILE_NON_DIRECTORY_FILE.bits() != 0;

        match fs::metadata(&path) {
            Ok(meta) => {
                if meta.is_dir() {
                    if req.create_disposition == CreateDisposition::FILE_CREATE || wants_non_dir {
                        return create_error(req.device_io_request, file_id, NtStatus::UNSUCCESSFUL);
                    }
                    self.open_files.insert(
                        file_id,
                        OpenEntry {
                            path,
                            file: None,
                            dir_entries: None,
                            dir_cursor: 0,
                        },
                    );
                    return create_ok(req.device_io_request, req.create_disposition, file_id);
                } else if wants_dir {
                    return create_error(req.device_io_request, file_id, NtStatus::NOT_A_DIRECTORY);
                }
            }
            Err(_) if wants_dir => {
                if (req.create_disposition == CreateDisposition::FILE_CREATE
                    || req.create_disposition == CreateDisposition::FILE_OPEN_IF)
                    && fs::create_dir_all(&path).is_ok()
                {
                    self.open_files.insert(
                        file_id,
                        OpenEntry {
                            path,
                            file: None,
                            dir_entries: None,
                            dir_cursor: 0,
                        },
                    );
                    return create_ok(req.device_io_request, req.create_disposition, file_id);
                }
                return create_error(req.device_io_request, file_id, NtStatus::NO_SUCH_FILE);
            }
            Err(_) => {}
        }

        let mut opts = OpenOptions::new();
        match req.create_disposition {
            CreateDisposition::FILE_OPEN => {
                opts.read(true);
                // Allow write if file exists and is writable
                let write_ok = OpenOptions::new().read(true).write(true).open(&path);
                if let Ok(file) = write_ok {
                    self.open_files.insert(
                        file_id,
                        OpenEntry {
                            path,
                            file: Some(file),
                            dir_entries: None,
                            dir_cursor: 0,
                        },
                    );
                    return create_ok(req.device_io_request, req.create_disposition, file_id);
                }
            }
            CreateDisposition::FILE_OPEN_IF => {
                opts.create(true).read(true).write(true);
            }
            CreateDisposition::FILE_CREATE => {
                opts.create_new(true).read(true).write(true);
            }
            CreateDisposition::FILE_SUPERSEDE | CreateDisposition::FILE_OVERWRITE_IF => {
                opts.create(true).truncate(true).read(true).write(true);
            }
            CreateDisposition::FILE_OVERWRITE => {
                opts.truncate(true).read(true).write(true);
            }
            _ => {
                opts.read(true);
            }
        }

        match opts.open(&path) {
            Ok(file) => {
                debug!(file_id, path = %path.display(), "opened redirected file");
                self.open_files.insert(
                    file_id,
                    OpenEntry {
                        path,
                        file: Some(file),
                        dir_entries: None,
                        dir_cursor: 0,
                    },
                );
                create_ok(req.device_io_request, req.create_disposition, file_id)
            }
            Err(err) => {
                debug!(error = %err, path = %path.display(), "failed to open redirected path");
                create_error(req.device_io_request, file_id, NtStatus::NO_SUCH_FILE)
            }
        }
    }

    fn handle_read(&mut self, req: DeviceReadRequest) -> PduResult<Vec<SvcMessage>> {
        let Some(entry) = self.open_files.get_mut(&req.device_io_request.file_id) else {
            return Ok(vec![SvcMessage::from(RdpdrPdu::DeviceReadResponse(
                DeviceReadResponse {
                    device_io_reply: DeviceIoResponse::new(
                        req.device_io_request,
                        NtStatus::NO_SUCH_FILE,
                    ),
                    read_data: Vec::new(),
                },
            ))]);
        };

        let Some(file) = entry.file.as_mut() else {
            return Ok(vec![SvcMessage::from(RdpdrPdu::DeviceReadResponse(
                DeviceReadResponse {
                    device_io_reply: DeviceIoResponse::new(
                        req.device_io_request,
                        NtStatus::UNSUCCESSFUL,
                    ),
                    read_data: Vec::new(),
                },
            ))]);
        };

        let len = usize::try_from(req.length).unwrap_or(0).min(4 * 1024 * 1024);
        let mut buf = vec![0u8; len];
        let result = file
            .seek(SeekFrom::Start(req.offset))
            .and_then(|_| file.read(&mut buf));

        match result {
            Ok(n) => {
                buf.truncate(n);
                Ok(vec![SvcMessage::from(RdpdrPdu::DeviceReadResponse(
                    DeviceReadResponse {
                        device_io_reply: DeviceIoResponse::new(
                            req.device_io_request,
                            NtStatus::SUCCESS,
                        ),
                        read_data: buf,
                    },
                ))])
            }
            Err(_) => Ok(vec![SvcMessage::from(RdpdrPdu::DeviceReadResponse(
                DeviceReadResponse {
                    device_io_reply: DeviceIoResponse::new(
                        req.device_io_request,
                        NtStatus::UNSUCCESSFUL,
                    ),
                    read_data: Vec::new(),
                },
            ))]),
        }
    }

    fn handle_write(&mut self, req: DeviceWriteRequest) -> PduResult<Vec<SvcMessage>> {
        let Some(entry) = self.open_files.get_mut(&req.device_io_request.file_id) else {
            return Ok(vec![SvcMessage::from(RdpdrPdu::DeviceWriteResponse(
                DeviceWriteResponse {
                    device_io_reply: DeviceIoResponse::new(
                        req.device_io_request,
                        NtStatus::NO_SUCH_FILE,
                    ),
                    length: 0,
                },
            ))]);
        };

        let Some(file) = entry.file.as_mut() else {
            return Ok(vec![SvcMessage::from(RdpdrPdu::DeviceWriteResponse(
                DeviceWriteResponse {
                    device_io_reply: DeviceIoResponse::new(
                        req.device_io_request,
                        NtStatus::UNSUCCESSFUL,
                    ),
                    length: 0,
                },
            ))]);
        };

        let result = file
            .seek(SeekFrom::Start(req.offset))
            .and_then(|_| file.write(&req.write_data))
            .and_then(|n| {
                file.flush()?;
                Ok(n)
            });

        match result {
            Ok(written) => Ok(vec![SvcMessage::from(RdpdrPdu::DeviceWriteResponse(
                DeviceWriteResponse {
                    device_io_reply: DeviceIoResponse::new(
                        req.device_io_request,
                        NtStatus::SUCCESS,
                    ),
                    length: u32::try_from(written).unwrap_or(0),
                },
            ))]),
            Err(_) => Ok(vec![SvcMessage::from(RdpdrPdu::DeviceWriteResponse(
                DeviceWriteResponse {
                    device_io_reply: DeviceIoResponse::new(
                        req.device_io_request,
                        NtStatus::UNSUCCESSFUL,
                    ),
                    length: 0,
                },
            ))]),
        }
    }

    fn handle_close(&mut self, req: DeviceCloseRequest) -> PduResult<Vec<SvcMessage>> {
        self.open_files.remove(&req.device_io_request.file_id);
        Ok(vec![SvcMessage::from(RdpdrPdu::DeviceCloseResponse(
            DeviceCloseResponse {
                device_io_response: DeviceIoResponse::new(req.device_io_request, NtStatus::SUCCESS),
            },
        ))])
    }

    fn handle_query_info(
        &mut self,
        req: ServerDriveQueryInformationRequest,
    ) -> PduResult<Vec<SvcMessage>> {
        let Some(entry) = self.open_files.get(&req.device_io_request.file_id) else {
            return Ok(vec![SvcMessage::from(
                RdpdrPdu::ClientDriveQueryInformationResponse(
                    ClientDriveQueryInformationResponse {
                        device_io_response: DeviceIoResponse::new(
                            req.device_io_request,
                            NtStatus::NO_SUCH_FILE,
                        ),
                        buffer: None,
                    },
                ),
            )]);
        };

        let Ok(meta) = fs::metadata(&entry.path) else {
            return Ok(vec![SvcMessage::from(
                RdpdrPdu::ClientDriveQueryInformationResponse(
                    ClientDriveQueryInformationResponse {
                        device_io_response: DeviceIoResponse::new(
                            req.device_io_request,
                            NtStatus::UNSUCCESSFUL,
                        ),
                        buffer: None,
                    },
                ),
            )]);
        };

        let name = entry
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let attrs = file_attributes(&meta, name);

        let buffer = if req.file_info_class_lvl == FileInformationClassLevel::FILE_BASIC_INFORMATION
        {
            let created = meta_time(meta.created());
            let modified = meta_time(meta.modified());
            let accessed = meta_time(meta.accessed());
            Some(FileInformationClass::Basic(FileBasicInformation {
                creation_time: created,
                last_access_time: accessed,
                last_write_time: modified,
                change_time: modified,
                file_attributes: attrs,
            }))
        } else if req.file_info_class_lvl == FileInformationClassLevel::FILE_STANDARD_INFORMATION {
            let size = i64::try_from(meta.len()).unwrap_or(0);
            Some(FileInformationClass::Standard(FileStandardInformation {
                allocation_size: size,
                end_of_file: size,
                number_of_links: 1,
                delete_pending: Boolean::False,
                directory: if meta.is_dir() {
                    Boolean::True
                } else {
                    Boolean::False
                },
            }))
        } else if req.file_info_class_lvl
            == FileInformationClassLevel::FILE_ATTRIBUTE_TAG_INFORMATION
        {
            Some(FileInformationClass::AttributeTag(
                FileAttributeTagInformation {
                    file_attributes: attrs,
                    reparse_tag: 0,
                },
            ))
        } else {
            None
        };

        let status = if buffer.is_some() {
            NtStatus::SUCCESS
        } else {
            NtStatus::NOT_SUPPORTED
        };

        Ok(vec![SvcMessage::from(
            RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
                device_io_response: DeviceIoResponse::new(req.device_io_request, status),
                buffer,
            }),
        )])
    }

    fn handle_query_volume(
        &mut self,
        req: ServerDriveQueryVolumeInformationRequest,
    ) -> PduResult<Vec<SvcMessage>> {
        let buffer = if req.fs_info_class_lvl
            == FileSystemInformationClassLevel::FILE_FS_FULL_SIZE_INFORMATION
        {
            Some(FileSystemInformationClass::FileFsFullSizeInformation(
                FileFsFullSizeInformation {
                    total_alloc_units: 100 * 1024 * 1024,
                    caller_available_alloc_units: 50 * 1024 * 1024,
                    actual_available_alloc_units: 50 * 1024 * 1024,
                    sectors_per_alloc_unit: 8,
                    bytes_per_sector: 512,
                },
            ))
        } else if req.fs_info_class_lvl
            == FileSystemInformationClassLevel::FILE_FS_ATTRIBUTE_INFORMATION
        {
            Some(FileSystemInformationClass::FileFsAttributeInformation(
                FileFsAttributeInformation {
                    file_system_attributes: FileSystemAttributes::FILE_CASE_PRESERVED_NAMES
                        | FileSystemAttributes::FILE_UNICODE_ON_DISK,
                    max_component_name_len: 260,
                    file_system_name: "NTFS".to_owned(),
                },
            ))
        } else if req.fs_info_class_lvl
            == FileSystemInformationClassLevel::FILE_FS_VOLUME_INFORMATION
        {
            Some(FileSystemInformationClass::FileFsVolumeInformation(
                FileFsVolumeInformation {
                    volume_creation_time: system_time_to_filetime(SystemTime::now()),
                    volume_serial_number: 0x5244_5031,
                    supports_objects: Boolean::False,
                    volume_label: "LocalShare".to_owned(),
                },
            ))
        } else {
            None
        };

        let status = if buffer.is_some() {
            NtStatus::SUCCESS
        } else {
            NtStatus::NOT_SUPPORTED
        };

        Ok(vec![SvcMessage::from(
            RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
                ClientDriveQueryVolumeInformationResponse {
                    device_io_reply: DeviceIoResponse::new(req.device_io_request, status),
                    buffer,
                },
            ),
        )])
    }

    fn handle_query_dir(
        &mut self,
        req: ServerDriveQueryDirectoryRequest,
    ) -> PduResult<Vec<SvcMessage>> {
        let initial = req.initial_query > 0;
        let not_found = if initial {
            NtStatus::NO_SUCH_FILE
        } else {
            NtStatus::NO_MORE_FILES
        };

        let next_path = {
            let Some(entry) = self.open_files.get_mut(&req.device_io_request.file_id) else {
                return Ok(vec![SvcMessage::from(
                    RdpdrPdu::ClientDriveQueryDirectoryResponse(
                        ClientDriveQueryDirectoryResponse {
                            device_io_reply: DeviceIoResponse::new(
                                req.device_io_request,
                                not_found,
                            ),
                            buffer: None,
                        },
                    ),
                )]);
            };

            if initial {
                let mut items = Vec::new();
                let query = req.path.trim_end_matches('*');
                if req.path.ends_with('*') {
                    if let Ok(read_dir) = fs::read_dir(&entry.path) {
                        for dir_entry in read_dir.flatten() {
                            items.push(dir_entry.path());
                        }
                    }
                } else if !query.is_empty() {
                    if let Some(exact) = resolve_under_root(&self.root, query) {
                        if exact.exists() {
                            items.push(exact);
                        }
                    }
                }
                entry.dir_entries = Some(items);
                entry.dir_cursor = 0;
            }

            let candidate = entry
                .dir_entries
                .as_ref()
                .and_then(|list| list.get(entry.dir_cursor).cloned());
            if candidate.is_some() {
                entry.dir_cursor += 1;
            }
            candidate
        };

        let Some(path) = next_path else {
            return Ok(vec![SvcMessage::from(
                RdpdrPdu::ClientDriveQueryDirectoryResponse(ClientDriveQueryDirectoryResponse {
                    device_io_reply: DeviceIoResponse::new(req.device_io_request, not_found),
                    buffer: None,
                }),
            )]);
        };

        let Ok(meta) = fs::metadata(&path) else {
            return Ok(vec![SvcMessage::from(
                RdpdrPdu::ClientDriveQueryDirectoryResponse(ClientDriveQueryDirectoryResponse {
                    device_io_reply: DeviceIoResponse::new(req.device_io_request, not_found),
                    buffer: None,
                }),
            )]);
        };

        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        let attrs = file_attributes(&meta, &file_name);

        if req.file_info_class_lvl == FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION {
            let created = meta_time(meta.created());
            let modified = meta_time(meta.modified());
            let accessed = meta_time(meta.accessed());
            let info = FileBothDirectoryInformation::new(
                created,
                created,
                accessed,
                modified,
                i64::try_from(meta.len()).unwrap_or(0),
                attrs,
                file_name,
            );
            Ok(vec![SvcMessage::from(
                RdpdrPdu::ClientDriveQueryDirectoryResponse(ClientDriveQueryDirectoryResponse {
                    device_io_reply: DeviceIoResponse::new(
                        req.device_io_request,
                        NtStatus::SUCCESS,
                    ),
                    buffer: Some(FileInformationClass::BothDirectory(info)),
                }),
            )])
        } else {
            Ok(vec![SvcMessage::from(
                RdpdrPdu::ClientDriveQueryDirectoryResponse(ClientDriveQueryDirectoryResponse {
                    device_io_reply: DeviceIoResponse::new(
                        req.device_io_request,
                        NtStatus::NOT_SUPPORTED,
                    ),
                    buffer: None,
                }),
            )])
        }
    }

    fn handle_set_info(
        &mut self,
        req: ServerDriveSetInformationRequest,
    ) -> PduResult<Vec<SvcMessage>> {
        let status = match self.open_files.get_mut(&req.device_io_request.file_id) {
            None => NtStatus::NO_SUCH_FILE,
            Some(entry) => match &req.set_buffer {
                FileInformationClass::Disposition(_) => {
                    let res = if entry.path.is_dir() {
                        fs::remove_dir_all(&entry.path)
                    } else {
                        fs::remove_file(&entry.path)
                    };
                    if res.is_ok() {
                        NtStatus::SUCCESS
                    } else {
                        NtStatus::UNSUCCESSFUL
                    }
                }
                FileInformationClass::EndOfFile(info) => {
                    if let Some(file) = entry.file.as_mut() {
                        if let Ok(len) = u64::try_from(info.end_of_file) {
                            if file.set_len(len).is_ok() {
                                NtStatus::SUCCESS
                            } else {
                                NtStatus::UNSUCCESSFUL
                            }
                        } else {
                            NtStatus::UNSUCCESSFUL
                        }
                    } else {
                        NtStatus::UNSUCCESSFUL
                    }
                }
                FileInformationClass::Rename(info) => {
                    if let Some(target) = resolve_under_root(&self.root, &info.file_name) {
                        if fs::rename(&entry.path, &target).is_ok() {
                            entry.path = target;
                            NtStatus::SUCCESS
                        } else {
                            NtStatus::UNSUCCESSFUL
                        }
                    } else {
                        NtStatus::ACCESS_DENIED
                    }
                }
                _ => NtStatus::SUCCESS,
            },
        };

        Ok(vec![SvcMessage::from(
            RdpdrPdu::ClientDriveSetInformationResponse(
                ClientDriveSetInformationResponse::new(&req, status).map_err(|e| encode_err!(e))?,
            ),
        )])
    }
}

impl_as_any!(LocalDriveBackend);

impl RdpdrBackend for LocalDriveBackend {
    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        debug!(?pdu, "drive announce response from server");
        Ok(())
    }

    fn handle_scard_call(
        &mut self,
        _req: DeviceControlRequest<ScardIoCtlCode>,
        _call: ScardCall,
    ) -> PduResult<()> {
        Ok(())
    }

    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        match req {
            ServerDriveIoRequest::ServerCreateDriveRequest(r) => self.handle_create(r),
            ServerDriveIoRequest::DeviceReadRequest(r) => self.handle_read(r),
            ServerDriveIoRequest::DeviceWriteRequest(r) => self.handle_write(r),
            ServerDriveIoRequest::DeviceCloseRequest(r) => self.handle_close(r),
            ServerDriveIoRequest::ServerDriveQueryInformationRequest(r) => {
                self.handle_query_info(r)
            }
            ServerDriveIoRequest::ServerDriveQueryVolumeInformationRequest(r) => {
                self.handle_query_volume(r)
            }
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(r) => self.handle_query_dir(r),
            ServerDriveIoRequest::ServerDriveSetInformationRequest(r) => self.handle_set_info(r),
            ServerDriveIoRequest::DeviceControlRequest(r) => Ok(vec![SvcMessage::from(
                RdpdrPdu::DeviceControlResponse(DeviceControlResponse {
                    device_io_reply: DeviceIoResponse::new(r.header, NtStatus::SUCCESS),
                    output_buffer: None,
                }),
            )]),
            ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(_)
            | ServerDriveIoRequest::ServerDriveLockControlRequest(_) => {
                warn!("ignoring unsupported drive notify/lock request");
                Ok(Vec::new())
            }
        }
    }
}

fn resolve_under_root(root: &Path, rdp_path: &str) -> Option<PathBuf> {
    let mut resolved = root.to_path_buf();
    let normalized = rdp_path.replace('\\', "/");
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        for comp in Path::new(part).components() {
            match comp {
                Component::Normal(seg) => resolved.push(seg),
                Component::CurDir => {}
                _ => return None,
            }
        }
    }
    Some(resolved)
}

fn create_ok(
    io: DeviceIoRequest,
    disposition: CreateDisposition,
    file_id: u32,
) -> PduResult<Vec<SvcMessage>> {
    let information = match disposition {
        CreateDisposition::FILE_OPEN_IF => Information::FILE_OPENED,
        CreateDisposition::FILE_OVERWRITE_IF => Information::FILE_OVERWRITTEN,
        _ => Information::FILE_SUPERSEDED,
    };
    Ok(vec![SvcMessage::from(RdpdrPdu::DeviceCreateResponse(
        DeviceCreateResponse {
            device_io_reply: DeviceIoResponse::new(io, NtStatus::SUCCESS),
            file_id,
            information,
        },
    ))])
}

fn create_error(
    io: DeviceIoRequest,
    file_id: u32,
    status: NtStatus,
) -> PduResult<Vec<SvcMessage>> {
    Ok(vec![SvcMessage::from(RdpdrPdu::DeviceCreateResponse(
        DeviceCreateResponse {
            device_io_reply: DeviceIoResponse::new(io, status),
            file_id,
            information: Information::empty(),
        },
    ))])
}

fn meta_time(t: std::io::Result<SystemTime>) -> i64 {
    t.map(system_time_to_filetime).unwrap_or(116_444_736_000_000_000)
}

fn system_time_to_filetime(t: SystemTime) -> i64 {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    secs.saturating_mul(10_000_000)
        .saturating_add(116_444_736_000_000_000)
}

fn file_attributes(meta: &fs::Metadata, name: &str) -> FileAttributes {
    let mut attrs = FileAttributes::empty();
    if meta.is_dir() {
        attrs |= FileAttributes::FILE_ATTRIBUTE_DIRECTORY;
    } else {
        attrs |= FileAttributes::FILE_ATTRIBUTE_ARCHIVE;
    }
    if name.starts_with('.') && name.len() > 1 {
        attrs |= FileAttributes::FILE_ATTRIBUTE_HIDDEN;
    }
    if meta.permissions().readonly() {
        attrs |= FileAttributes::FILE_ATTRIBUTE_READONLY;
    }
    attrs
}
