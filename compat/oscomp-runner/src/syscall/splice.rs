use alloc::{sync::Arc, vec::Vec};
use axerrno::{AxError, AxResult, LinuxError};
use core::sync::atomic::Ordering;

use super::{
    current_pcb, fd_entry_of, read_user_vec, require_file_write, wait_for_io, with_file_size_limit,
    with_pipe_space, write_file_transfer, write_stream_part, write_user_bytes,
};
use crate::process::{
    FdEntry, FdKind, MemPipe, O_APPEND, O_NONBLOCK, O_PATH, O_RDWR, O_WRONLY, PipeBuffer, PipeWrite,
};

const SPLICE_NONBLOCK: u32 = 2;
const SPLICE_VALID_FLAGS: u32 = 0xf;
const MAX_BATCH: usize = 64 * 1024;

fn input_stream(entry: &FdEntry) -> Option<&Arc<MemPipe>> {
    match &entry.kind {
        FdKind::PipeRead(pipe) | FdKind::PipeWrite(pipe) | FdKind::PipeReadWrite(pipe) => {
            Some(pipe)
        }
        FdKind::SocketPair { rx, .. } if rx.datagrams.is_none() => Some(rx),
        _ => None,
    }
}

fn output_stream(entry: &FdEntry) -> Option<&Arc<MemPipe>> {
    match &entry.kind {
        FdKind::PipeRead(pipe) | FdKind::PipeWrite(pipe) | FdKind::PipeReadWrite(pipe) => {
            Some(pipe)
        }
        FdKind::SocketPair { tx, .. } if tx.datagrams.is_none() => Some(tx),
        _ => None,
    }
}

fn is_pipe(entry: &FdEntry) -> bool {
    matches!(
        entry.kind,
        FdKind::PipeRead(_) | FdKind::PipeWrite(_) | FdKind::PipeReadWrite(_)
    )
}

enum PipeTransfer {
    Consume,
    Duplicate,
}

enum Transfer {
    WaitInput,
    WaitOutput,
    Done(usize, bool),
}

fn splice_streams(
    input: &Arc<MemPipe>,
    output: &Arc<MemPipe>,
    count: usize,
    nonblocking: bool,
    mode: PipeTransfer,
) -> AxResult<usize> {
    if Arc::ptr_eq(input, output) {
        return Err(AxError::InvalidInput);
    }
    let transfer = |src: &mut PipeBuffer, dst: &mut PipeBuffer| -> AxResult<Transfer> {
        if output.readers.load(Ordering::Acquire) == 0 {
            return Err(AxError::BrokenPipe);
        }
        if src.is_empty() {
            return Ok(if input.writers.load(Ordering::Acquire) == 0 {
                Transfer::Done(0, false)
            } else {
                Transfer::WaitInput
            });
        }
        if dst.occupied_capacity() >= output.capacity() {
            return Ok(Transfer::WaitOutput);
        }
        let before = src.occupied_capacity();
        let copied = match mode {
            PipeTransfer::Consume => src.move_splice_to(dst, output.capacity(), count)?,
            PipeTransfer::Duplicate => src.duplicate_for_tee(dst, output.capacity(), count)?,
        };
        Ok(Transfer::Done(copied, src.occupied_capacity() < before))
    };

    loop {
        let read_generation = input.read_generation.load(Ordering::Acquire);
        let write_generation = output.write_generation.load(Ordering::Acquire);
        // Two calls can transfer between the same endpoints in opposite directions.
        let result = if Arc::as_ptr(input) < Arc::as_ptr(output) {
            transfer(&mut input.buffer.lock(), &mut output.buffer.lock())
        } else {
            let mut dst = output.buffer.lock();
            transfer(&mut input.buffer.lock(), &mut dst)
        };
        match result {
            Err(AxError::BrokenPipe) => {
                current_pcb()
                    .lock()
                    .pending_signals
                    .lock()
                    .add(crate::task::SIGPIPE as i32);
                return Err(AxError::BrokenPipe);
            }
            Err(error) => return Err(error),
            Ok(Transfer::Done(copied, wake_writers)) => {
                if wake_writers {
                    input.notify_writers();
                }
                if copied != 0 {
                    output.notify_readers();
                }
                return Ok(copied);
            }
            Ok(_) if nonblocking => return Err(AxError::WouldBlock),
            Ok(Transfer::WaitInput) => {
                wait_for_io(&input.read_wait, &input.read_generation, read_generation)?;
            }
            Ok(Transfer::WaitOutput) => {
                wait_for_io(
                    &output.write_wait,
                    &output.write_generation,
                    write_generation,
                )?;
            }
        }
    }
}

fn splice_to_stream(
    input: &FdEntry,
    output: &MemPipe,
    offset: &mut Option<u64>,
    count: usize,
    nonblocking: bool,
) -> AxResult<usize> {
    let content = match input.kind {
        FdKind::File => crate::procfs::read_fd_content(input)?,
        FdKind::Char(node) if node.major == 1 && matches!(node.minor, 5 | 7) => None,
        _ => return Err(AxError::InvalidInput),
    };
    let copy = |pos: &mut u64| -> AxResult<usize> {
        let space = with_pipe_space(output, O_NONBLOCK, |queue, capacity| {
            Ok(capacity.saturating_sub(queue.occupied_capacity()))
        })?;
        let count = count
            .min(MAX_BATCH)
            .min(space.saturating_sub(*pos as usize % memory_addr::PAGE_SIZE_4K));
        if count == 0 {
            return Err(AxError::WouldBlock);
        }
        if pos
            .checked_add(count as u64)
            .is_none_or(|end| end > i64::MAX as u64)
        {
            return Err(AxError::InvalidInput);
        }
        let data = if let Some(content) = &content {
            crate::memfs::read_range(content, *pos, count).to_vec()
        } else if let FdKind::Char(node) = input.kind {
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(count)
                .map_err(|_| AxError::NoMemory)?;
            bytes.resize(count, 0);
            let read = node.driver.read(&mut bytes)?;
            bytes.truncate(read);
            bytes
        } else {
            input.read_file_at(*pos, count)?
        };
        if data.is_empty() {
            return Ok(0);
        }
        let description = PipeWrite::File {
            offset: *pos as usize,
        };
        let written = write_stream_part(output, O_NONBLOCK, &data, description)?;
        if matches!(input.kind, FdKind::File) {
            *pos += written as u64;
        }
        Ok(written)
    };

    loop {
        let generation = output.write_generation.load(Ordering::Acquire);
        let result = match offset {
            Some(offset) => copy(offset),
            None => copy(&mut input.offset.lock()),
        };
        if nonblocking || !matches!(result, Err(AxError::WouldBlock)) {
            return result;
        }
        // Release the file cursor before waiting on the pipe.
        wait_for_io(&output.write_wait, &output.write_generation, generation)?;
    }
}

fn splice_from_stream(
    input: &MemPipe,
    output: &FdEntry,
    offset: &mut Option<u64>,
    count: usize,
    nonblocking: bool,
) -> AxResult<usize> {
    match output.kind {
        FdKind::File => require_file_write(output)?,
        FdKind::Char(node) if node.major == 1 && matches!(node.minor, 3 | 5) => {}
        _ => return Err(AxError::InvalidInput),
    }
    let copy = |pos: &mut u64, limit: &crate::memfs::FileSizeLimit| -> AxResult<usize> {
        let mut queue = input.buffer.lock();
        if queue.is_empty() {
            return if input.writers.load(Ordering::Acquire) == 0 {
                Ok(0)
            } else {
                Err(AxError::WouldBlock)
            };
        }
        let data = queue.peek_for_splice(count.min(MAX_BATCH))?;
        let written = if let FdKind::Char(node) = output.kind {
            node.driver.write(&data)?
        } else {
            if pos
                .checked_add(data.len() as u64)
                .is_none_or(|end| end > i64::MAX as u64)
            {
                return Err(AxError::InvalidInput);
            }
            write_file_transfer(output, pos, &data, limit)?
        };
        let wake_writers = queue.consume_for_splice(written, input.capacity());
        drop(queue);
        if wake_writers {
            input.notify_writers();
        }
        Ok(written)
    };
    loop {
        let generation = input.read_generation.load(Ordering::Acquire);
        let result = with_file_size_limit(|limit| match offset {
            Some(offset) => copy(offset, limit),
            None => copy(&mut output.offset.lock(), limit),
        });
        if nonblocking || !matches!(result, Err(AxError::WouldBlock)) {
            return result;
        }
        wait_for_io(&input.read_wait, &input.read_generation, generation)?;
    }
}

fn require_stream_modes(input: &FdEntry, output: &FdEntry) -> AxResult {
    if input.flags & (O_PATH | O_WRONLY) != 0
        || output.flags & O_PATH != 0
        || output.flags & (O_WRONLY | O_RDWR) == 0
    {
        return Err(AxError::BadFileDescriptor);
    }
    Ok(())
}

pub(super) fn duplicate(fd_in: usize, fd_out: usize, count: usize, flags: u32) -> AxResult<isize> {
    if flags & !SPLICE_VALID_FLAGS != 0 {
        return Err(AxError::InvalidInput);
    }
    if count == 0 {
        return Ok(0);
    }
    let input = fd_entry_of(fd_in)?;
    let output = fd_entry_of(fd_out)?;
    require_stream_modes(&input, &output)?;
    if !is_pipe(&input) || !is_pipe(&output) {
        return Err(AxError::InvalidInput);
    }
    let source = input_stream(&input).ok_or(AxError::InvalidInput)?;
    let target = output_stream(&output).ok_or(AxError::InvalidInput)?;
    let nonblocking =
        flags & SPLICE_NONBLOCK != 0 || (input.flags | output.flags) & O_NONBLOCK != 0;
    let count = crate::uaccess::clamp_rw_count(count);
    Ok(splice_streams(source, target, count, nonblocking, PipeTransfer::Duplicate)? as isize)
}

pub(super) fn transfer(
    fd_in: usize,
    off_in: usize,
    fd_out: usize,
    off_out: usize,
    count: usize,
    flags: u32,
) -> AxResult<isize> {
    if count == 0 {
        return Ok(0);
    }
    if flags & !SPLICE_VALID_FLAGS != 0 {
        return Err(AxError::InvalidInput);
    }
    let input = fd_entry_of(fd_in)?;
    let output = fd_entry_of(fd_out)?;
    require_stream_modes(&input, &output)?;
    if !is_pipe(&input) && !is_pipe(&output) {
        return Err(AxError::InvalidInput);
    }
    let source = input_stream(&input);
    let target = output_stream(&output);
    if source.is_some() && off_in != 0 || target.is_some() && off_out != 0 {
        return Err(LinuxError::ESPIPE.into());
    }
    if target.is_none() && output.flags & O_APPEND != 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let read_offset = |pointer| -> AxResult<Option<u64>> {
        if pointer == 0 {
            return Ok(None);
        }
        let bytes = read_user_vec(&pcb.lock(), pointer, size_of::<i64>())?;
        let offset = i64::from_le_bytes(bytes.try_into().unwrap());
        Ok(Some(
            u64::try_from(offset).map_err(|_| AxError::InvalidInput)?,
        ))
    };
    let mut position_in = read_offset(off_in)?;
    let mut position_out = read_offset(off_out)?;
    let nonblocking = flags & SPLICE_NONBLOCK != 0
        || source.is_some() && input.flags & O_NONBLOCK != 0
        || target.is_some() && output.flags & O_NONBLOCK != 0;
    let count = crate::uaccess::clamp_rw_count(count);

    let n = match (source, target) {
        (Some(src), Some(dst)) => {
            splice_streams(src, dst, count, nonblocking, PipeTransfer::Consume)?
        }
        (None, Some(dst)) => splice_to_stream(&input, dst, &mut position_in, count, nonblocking)?,
        (Some(src), None) => {
            splice_from_stream(src, &output, &mut position_out, count, nonblocking)?
        }
        (None, None) => return Err(AxError::InvalidInput),
    };
    if n != 0 {
        if let Some(position) = position_in {
            write_user_bytes(&pcb.lock(), off_in, &position.to_le_bytes())?;
        }
        if let Some(position) = position_out {
            write_user_bytes(&pcb.lock(), off_out, &position.to_le_bytes())?;
        }
    }
    Ok(n as isize)
}

/// Pin ordinary user pages while their slots are queued. MOVE, MORE and GIFT
/// do not require the consumer to steal the page; our consumers retain or copy it.
fn user_to_pipe(pipe: &MemPipe, vectors: &[(usize, usize)], nonblocking: bool) -> AxResult<usize> {
    use memory_addr::{PAGE_SIZE_4K, VirtAddr};

    let aspace = current_pcb().lock().aspace.clone();
    let flags = if nonblocking { O_NONBLOCK } else { 0 };
    let count = with_pipe_space(pipe, flags, |queue, capacity| {
        let mut aspace = aspace.lock();
        let mut done = 0;
        for &(mut address, mut remaining) in vectors {
            while remaining != 0 {
                if queue.occupied_capacity() >= capacity {
                    return Ok(done);
                }
                let offset = address % PAGE_SIZE_4K;
                let count = remaining.min(PAGE_SIZE_4K - offset);
                let appended = aspace
                    .pin_user_page(VirtAddr::from_usize(address))
                    .map_err(AxError::from)
                    .and_then(|page| queue.push_user_page(page, offset, count));
                match appended {
                    Ok(n) => {
                        done += n;
                        remaining -= n;
                        address += n;
                    }
                    Err(_) if done != 0 => return Ok(done),
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(done)
    })?;
    pipe.notify_readers();
    Ok(count)
}

fn pipe_to_user(
    pipe: &MemPipe,
    vectors: &[(usize, usize)],
    total: usize,
    nonblocking: bool,
) -> AxResult<usize> {
    use axhal::paging::MappingFlags;
    use memory_addr::VirtAddr;

    let aspace = current_pcb().lock().aspace.clone();
    loop {
        let generation = pipe.read_generation.load(Ordering::Acquire);
        let mut queue = pipe.buffer.lock();
        if queue.is_empty() {
            if pipe.writers.load(Ordering::Acquire) == 0 {
                return Ok(0);
            }
            drop(queue);
            if nonblocking {
                return Err(AxError::WouldBlock);
            }
            wait_for_io(&pipe.read_wait, &pipe.read_generation, generation)?;
            continue;
        }

        let mut index = 0;
        let mut offset = 0;
        let mut done = 0;
        let mut wake_writers = false;
        let mut aspace = aspace.lock();
        // Linux's pipe-to-user actor commits one pipe slot at a time. A fault
        // halfway through a slot leaves that slot available for a retry.
        let result = (|| -> AxResult<usize> {
            while done < total && !queue.is_empty() {
                let count = queue.first_slot_len().min(total - done);
                let data = queue.peek_for_splice(count)?;
                let mut consumed = 0;
                while consumed < count {
                    while offset == vectors[index].1 {
                        index += 1;
                        offset = 0;
                    }
                    let (base, length) = vectors[index];
                    let address = VirtAddr::from_usize(base + offset);
                    let page_left =
                        memory_addr::PAGE_SIZE_4K - (base + offset) % memory_addr::PAGE_SIZE_4K;
                    let n = (length - offset).min(count - consumed).min(page_left);
                    super::prepare_user_buffer(&mut aspace, address, n, MappingFlags::WRITE)?;
                    aspace.write(address, &data[consumed..consumed + n])?;
                    consumed += n;
                    offset += n;
                }
                wake_writers |= queue.consume_for_splice(count, pipe.capacity());
                done += count;
            }
            Ok(done)
        })();
        drop(aspace);
        drop(queue);
        if wake_writers {
            pipe.notify_writers();
        }
        return if done != 0 { Ok(done) } else { result };
    }
}

pub(super) fn user_vectors(fd: usize, iov: usize, count: usize, flags: u32) -> AxResult<isize> {
    if flags & !SPLICE_VALID_FLAGS != 0 {
        return Err(AxError::InvalidInput);
    }
    let pcb = current_pcb();
    let task = pcb.lock();
    let table = task.fd_table.lock();
    let entry = table.get(fd).cloned();
    if entry.as_ref().is_some_and(|e| e.flags & O_PATH != 0)
        || (entry.is_none() && table.get_socket(fd).is_none())
    {
        return Err(AxError::BadFileDescriptor);
    }
    drop(table);
    drop(task);

    let mut vectors = super::read_iovecs(iov, count)?;
    let mut total = 0;
    for (address, len) in &mut vectors {
        if *len > isize::MAX as usize {
            return Err(AxError::InvalidInput);
        }
        if address
            .checked_add(*len)
            .is_none_or(|end| end > crate::uaccess::USER_SPACE_END)
        {
            return Err(AxError::BadAddress);
        }
        *len = (*len).min(crate::uaccess::MAX_RW_COUNT - total);
        total += *len;
    }
    if total == 0 {
        return Ok(0);
    }

    let entry = entry.ok_or(AxError::BadFileDescriptor)?;
    let nonblocking = flags & SPLICE_NONBLOCK != 0;
    let n = match &entry.kind {
        FdKind::PipeRead(pipe) => pipe_to_user(pipe, &vectors, total, nonblocking)?,
        FdKind::PipeWrite(pipe) | FdKind::PipeReadWrite(pipe) => {
            user_to_pipe(pipe, &vectors, nonblocking)?
        }
        _ => return Err(AxError::BadFileDescriptor),
    };
    Ok(n as isize)
}
