//! NT relative opens keep publication operations attached to one directory
//! handle, including while another process renames that directory.
use std::{ffi::OsStr, os::windows::ffi::OsStrExt};
use super::{FileId, Metadata, FileKind, OpenMode, validate_entry_name};
use std::{fs::{File, OpenOptions}, io, mem, os::windows::{fs::OpenOptionsExt, io::{AsRawHandle, FromRawHandle}}, path::Path, ptr};
use windows_sys::{
    Wdk::{Foundation::OBJECT_ATTRIBUTES, Storage::FileSystem::{
        FILE_CREATE, FILE_DISPOSITION_INFORMATION, FILE_OPEN, FILE_OPEN_IF,
        FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT,
        FileDispositionInformation, FileRenameInformation, NtCreateFile, NtSetInformationFile,
    }},
    Win32::{Foundation::{INVALID_HANDLE_VALUE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, UNICODE_STRING},
        Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_NORMAL,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, GetFileInformationByHandle,
            ReOpenFile, SYNCHRONIZE}, System::IO::IO_STATUS_BLOCK},
};

const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

fn status(result: i32) -> io::Result<()> {
    if result < 0 {
        // SAFETY: this conversion accepts any NTSTATUS.
        Err(io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(result) } as i32))
    } else { Ok(()) }
}

pub(super) fn file_id(file: &File) -> io::Result<FileId> {
    let mut info = mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the File owns the handle and the API initializes info on success.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    Ok(FileId { backend: 0, dev: u64::from(info.dwVolumeSerialNumber),
        ino: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow) })
}

pub(super) fn metadata_handle(path: &Path) -> io::Result<File> {
    OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)
}

pub(super) fn directory(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().access_mode(FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)?;
    if !file.metadata()?.is_dir() { return Err(io::ErrorKind::NotADirectory.into()); }
    Ok(file)
}

fn component(name: &OsStr) -> io::Result<Vec<u16>> {
    validate_entry_name(name)?;
    if name.as_encoded_bytes().iter().any(|b| matches!(b, b'\\' | b':')) { return Err(io::ErrorKind::InvalidInput.into()); }
    let wide: Vec<_> = name.encode_wide().collect();
    if wide.len() > usize::from(u16::MAX) / 2 { return Err(io::ErrorKind::InvalidInput.into()); }
    Ok(wide)
}

fn child(dir: &File, name: &OsStr, access: u32, disposition: u32, flags: u32) -> io::Result<File> {
    let mut wide = component(name)?;
    let len = (wide.len() * 2) as u16;
    let name = UNICODE_STRING { Length: len, MaximumLength: len, Buffer: wide.as_mut_ptr() };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32, RootDirectory: dir.as_raw_handle(),
        ObjectName: &name, Attributes: OBJ_CASE_INSENSITIVE, ..Default::default()
    };
    let mut handle = ptr::null_mut();
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: all buffers and the parent handle live for this synchronous call.
    status(unsafe { NtCreateFile(&mut handle, access | SYNCHRONIZE, &attributes, &mut io, ptr::null(),
        FILE_ATTRIBUTE_NORMAL, SHARE, disposition, FILE_SYNCHRONOUS_IO_NONALERT | flags, ptr::null(), 0) })?;
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub(super) fn open(dir: &File, name: &OsStr, mode: OpenMode) -> io::Result<File> {
    let (access, disposition) = match mode {
        OpenMode::Read => (FILE_GENERIC_READ, FILE_OPEN),
        OpenMode::ReadWrite => (FILE_GENERIC_READ | FILE_GENERIC_WRITE, FILE_OPEN_IF),
        OpenMode::CreateNew => (FILE_GENERIC_WRITE, FILE_CREATE),
    };
    child(dir, name, access, disposition, 0)
}

pub(super) fn stat(dir: &File, name: &OsStr) -> io::Result<Metadata> {
    let meta = child(dir, name, FILE_READ_ATTRIBUTES, FILE_OPEN, 0)?.metadata()?;
    Ok(Metadata { kind: if meta.is_dir() { FileKind::Directory } else { FileKind::File }, len: meta.len() })
}

pub(super) fn child_id(dir: &File, name: &OsStr) -> io::Result<FileId> {
    file_id(&child(dir, name, FILE_READ_ATTRIBUTES, FILE_OPEN, 0)?)
}

pub(super) fn rename(dir: &File, from: &OsStr, to: &OsStr) -> io::Result<()> {
    let wide = component(to)?;
    let file = child(dir, from, DELETE, FILE_OPEN, FILE_OPEN_REPARSE_POINT)?;
    let offset = mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
    let len = (offset + wide.len() * 2).max(size_of::<FILE_RENAME_INFORMATION>());
    let mut storage = vec![0usize; len.div_ceil(size_of::<usize>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    let mut io = IO_STATUS_BLOCK::default();
    /*
     * SAFETY: storage is pointer-aligned and includes every UTF-16 code unit in
     * the flexible trailing member. Both directory and source remain open.
     */
    unsafe {
        (*info).Anonymous.ReplaceIfExists = true;
        (*info).RootDirectory = dir.as_raw_handle();
        (*info).FileNameLength = (wide.len() * 2) as u32;
        ptr::copy_nonoverlapping(wide.as_ptr(), storage.as_mut_ptr().cast::<u8>().add(offset).cast(), wide.len());
        status(NtSetInformationFile(file.as_raw_handle(), &mut io, info.cast(), len as u32, FileRenameInformation))
    }
}

pub(super) fn remove(dir: &File, name: &OsStr) -> io::Result<()> {
    let file = child(dir, name, DELETE, FILE_OPEN, FILE_OPEN_REPARSE_POINT)?;
    let info = FILE_DISPOSITION_INFORMATION { DeleteFile: true };
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: info is the fixed-size input for this information class.
    status(unsafe { NtSetInformationFile(file.as_raw_handle(), &mut io, (&raw const info).cast(),
        size_of::<FILE_DISPOSITION_INFORMATION>() as u32, FileDispositionInformation) })
}

pub(super) fn sync_dir(dir: &File) -> io::Result<()> {
    /*
     * FlushFileBuffers requires a write handle. Readers can pin read-only
     * directories without acquiring those rights. ReOpenFile retains identity.
     */
    let handle = unsafe { ReOpenFile(dir.as_raw_handle(), FILE_GENERIC_WRITE, SHARE, FILE_FLAG_BACKUP_SEMANTICS) };
    if handle == INVALID_HANDLE_VALUE { return Err(io::Error::last_os_error()); }
    unsafe { File::from_raw_handle(handle) }.sync_all()
}
