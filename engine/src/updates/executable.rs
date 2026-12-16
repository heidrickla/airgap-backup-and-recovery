use super::Res;
use std::fs::File;
use std::os::unix::fs::FileExt;

const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Architecture {
    is_64bit: bool,
    machine: u16,
}

pub(super) fn running_architecture() -> Res<Architecture> {
    let engine = File::open("/proc/self/exe")
        .map_err(|e| format!("Cannot open the running Airgap engine: {e}"))?;
    let (_, arch) = header(&engine)?;
    Ok(arch)
}

pub(super) fn check(file: &File, arch: Architecture) -> Res<()> {
    let (header, actual) = header(file)?;
    if actual != arch {
        return Err("ELF architecture differs from the running Airgap engine".into());
    }

    let len = file.metadata().map_err(|e| e.to_string())?.len();
    let (header_len, program_len, lengths_at) = if arch.is_64bit {
        (64_u16, 56_u16, 52)
    } else {
        (52_u16, 32_u16, 40)
    };
    let entry = word(&header, 24, arch.is_64bit);
    let programs_at = word(&header, if arch.is_64bit { 32 } else { 28 }, arch.is_64bit);
    let program_count = half(&header, lengths_at + 4);
    let table_end = programs_at.checked_add(u64::from(program_len) * u64::from(program_count));
    if entry == 0
        || half(&header, lengths_at) != header_len
        || half(&header, lengths_at + 2) != program_len
        || program_count == 0
        || programs_at < u64::from(header_len)
        || table_end.is_none_or(|end| end > len)
    {
        return Err("Invalid ELF entry point or program header table".into());
    }
    let mut executable_segment = false;
    let mut entry_mapped = false;
    for index in 0..u64::from(program_count) {
        let mut program = [0; 56];
        file.read_exact_at(
            &mut program[..usize::from(program_len)],
            programs_at + index * u64::from(program_len),
        )
        .map_err(|e| format!("Cannot read ELF program header: {e}"))?;
        if quad(&program, 0) != PT_LOAD {
            continue;
        }
        let (flags_at, offset_at, address_at, file_len_at, memory_len_at) = if arch.is_64bit {
            (4, 8, 16, 32, 40)
        } else {
            (24, 4, 8, 16, 20)
        };
        let offset = word(&program, offset_at, arch.is_64bit);
        let address = word(&program, address_at, arch.is_64bit);
        let file_len = word(&program, file_len_at, arch.is_64bit);
        let memory_len = word(&program, memory_len_at, arch.is_64bit);
        if file_len > memory_len
            || offset.checked_add(file_len).is_none_or(|end| end > len)
            || address.checked_add(memory_len).is_none()
        {
            return Err("ELF load segment falls outside the executable image".into());
        }
        executable_segment |= file_len > 0 && quad(&program, flags_at) & PF_X != 0;
        // Some native ABIs put a function descriptor in a data segment at the entry point.
        entry_mapped |= entry
            .checked_sub(address)
            .is_some_and(|delta| delta < file_len);
    }
    if !executable_segment || !entry_mapped {
        return Err("ELF has no executable load segment or mapped entry point".into());
    }
    Ok(())
}

fn header(file: &File) -> Res<([u8; 64], Architecture)> {
    let mut header = [0; 64];
    file.read_exact_at(&mut header, 0)
        .map_err(|e| format!("Cannot read ELF header: {e}"))?;
    let native_endian = if cfg!(target_endian = "little") { 1 } else { 2 };
    if &header[..4] != b"\x7fELF"
        || !matches!(header[4], 1 | 2)
        || header[5] != native_endian
        || header[6] != 1
        || !matches!(header[7], 0 | 3)
        || !matches!(half(&header, 16), 2 | 3)
        || quad(&header, 20) != 1
    {
        return Err("Expected a native-endian Linux ELF executable".into());
    }
    Ok((
        header,
        Architecture {
            is_64bit: header[4] == 2,
            machine: half(&header, 18),
        },
    ))
}

fn half(bytes: &[u8], offset: usize) -> u16 {
    u16::from_ne_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn quad(bytes: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn word(bytes: &[u8], offset: usize, is_64bit: bool) -> u64 {
    if is_64bit {
        u64::from_ne_bytes(bytes[offset..offset + 8].try_into().unwrap())
    } else {
        u64::from(quad(bytes, offset))
    }
}
