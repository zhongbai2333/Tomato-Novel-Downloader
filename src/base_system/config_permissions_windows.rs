use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SE_FILE_OBJECT,
    SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, READ_CONTROL,
    WRITE_DAC,
};

const PRIVATE_DACL: &str = "D:P(A;;FA;;;OW)(A;;FA;;;SY)";

pub(super) fn open(path: &Path) -> io::Result<File> {
    let open_with_access = |access| {
        OpenOptions::new()
            .access_mode(access)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    };
    match open_with_access(GENERIC_READ) {
        // Data can be readable even if the ACL itself cannot be queried.
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            open_with_access(FILE_GENERIC_READ & !READ_CONTROL)
        }
        result => result,
    }
}

pub(super) fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(GENERIC_READ | GENERIC_WRITE | WRITE_DAC)
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub(super) fn validate_regular(metadata: &Metadata) -> io::Result<()> {
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "configuration must be a regular file",
        ));
    }
    Ok(())
}

pub(super) fn is_private(file: &File) -> io::Result<bool> {
    let mut descriptor = null_mut();
    // Query the same file handle used to read the configuration, without changing its ACL.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }

    let (mut sddl, mut len) = (null_mut(), 0);
    // Both buffers are allocated by Windows. Capture the error before freeing the descriptor.
    let result = unsafe {
        let result = if ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            1,
            DACL_SECURITY_INFORMATION,
            &mut sddl,
            &mut len,
        ) == 0
        {
            Err(io::Error::last_os_error())
        } else {
            let value = String::from_utf16_lossy(std::slice::from_raw_parts(sddl, len as usize));
            LocalFree(sddl.cast());
            Ok(value)
        };
        LocalFree(descriptor.cast());
        result
    }?;
    Ok(result
        .trim_end_matches('\0')
        .strip_prefix("D:")
        .is_some_and(|dacl| {
            dacl.split_once('(').is_some_and(|(flags, entries)| {
                flags.contains('P')
                    && matches!(
                        entries,
                        "A;;FA;;;OW)(A;;FA;;;SY)" | "A;;FA;;;SY)(A;;FA;;;OW)"
                    )
            })
        }))
}

pub(super) fn restrict(file: &File) -> io::Result<()> {
    validate_regular(&file.metadata()?)?;
    let policy: Vec<u16> = PRIVATE_DACL.encode_utf16().chain([0]).collect();
    let mut descriptor = null_mut();
    // The policy is NUL-terminated. Windows allocates the resulting descriptor.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            policy.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }

    let (mut present, mut defaulted, mut dacl) = (0, 0, null_mut());
    // DACL storage belongs to the descriptor and is live through SetSecurityInfo.
    let result = unsafe {
        if GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted) == 0 {
            Err(io::Error::last_os_error())
        } else if present == 0 || dacl.is_null() {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing configuration ACL",
            ))
        } else {
            let status = SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                dacl,
                null(),
            );
            if status == 0 {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(status as i32))
            }
        }
    };
    // SetSecurityInfo has copied the policy.
    unsafe { LocalFree(descriptor.cast()) };
    result
}
