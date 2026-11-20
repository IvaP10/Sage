//! Path-free extraction and independent XLSX readback in the local document helpers.

use sage_protocol::pdf_tables::{PdfTables, WorkbookReadback};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{CoreError, CoreResult};

pub(crate) fn is_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        super::ocr_worker_path().is_ok() && super::worker_path().is_ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub(crate) async fn extract(source: &[u8]) -> CoreResult<PdfTables> {
    let reply = exchange(Operation::Extract, source).await?;
    let tables: PdfTables = serde_json::from_slice(&reply).map_err(|_| invalid_response())?;
    if tables.source_sha256 != format!("{:x}", Sha256::digest(source))
        || tables.validate().is_none()
    {
        return Err(invalid_response());
    }
    Ok(tables)
}

pub(crate) async fn build_workbook(tables: &PdfTables) -> CoreResult<Zeroizing<Vec<u8>>> {
    let expected = tables.worksheets().ok_or_else(invalid_response)?;
    let json = Zeroizing::new(serde_json::to_vec(tables)?);
    let workbook = exchange(Operation::Write, &json).await?;
    let checked = read_workbook(&workbook).await?;
    let expected = Zeroizing::new(serde_json::to_vec(&expected)?);
    if checked.worksheets_sha256 != format!("{:x}", Sha256::digest(&*expected)) {
        return Err(CoreError::VerificationFailed(
            "The workbook cells differ from the approved PDF extraction".into(),
        ));
    }
    Ok(workbook)
}

async fn read_workbook(bytes: &[u8]) -> CoreResult<WorkbookReadback> {
    if !bytes.starts_with(b"PK\x03\x04") {
        return Err(invalid_response());
    }
    let reply = exchange(Operation::Read, bytes).await?;
    let result: WorkbookReadback =
        serde_json::from_slice(&reply).map_err(|_| invalid_response())?;
    if result.workbook_sha256 != format!("{:x}", Sha256::digest(bytes))
        || !crate::features::valid_lower_hex_digest(&result.worksheets_sha256)
    {
        return Err(invalid_response());
    }
    Ok(result)
}

fn invalid_response() -> CoreError {
    CoreError::VerificationFailed("The document helper did not return a matching result".into())
}

#[derive(Clone, Copy)]
enum Operation {
    Extract,
    Write,
    Read,
}

#[cfg(not(target_os = "macos"))]
async fn exchange(_operation: Operation, _payload: &[u8]) -> CoreResult<Zeroizing<Vec<u8>>> {
    Err(CoreError::ExecutorUnavailable(
        "PDF table export requires the macOS document helpers".into(),
    ))
}

#[cfg(target_os = "macos")]
async fn exchange(operation: Operation, payload: &[u8]) -> CoreResult<Zeroizing<Vec<u8>>> {
    use std::{process::Stdio, time::Duration};

    use sage_protocol::pdf_tables::{
        MAX_JSON_BYTES, MAX_WORKBOOK_BYTES, PDF_TABLE_REQUEST, PDF_TABLE_RESPONSE,
        WORKBOOK_READ_REQUEST, WORKBOOK_RESPONSE, WORKBOOK_WRITE_REQUEST,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        process::Command,
        time::{Instant, timeout_at},
    };

    use super::{
        DOCUMENT_WORKER_LIMIT, MAX_SOURCE_BYTES, MAX_WORKER_MEMORY_BYTES, WORKER_TIMEOUT,
        ocr_worker_path, settle_failed_worker, watch_memory_budget, worker_path,
    };

    let (executable, magic, response, max_input, max_output, timeout, failure) = match operation {
        Operation::Extract => (
            ocr_worker_path()?,
            PDF_TABLE_REQUEST,
            PDF_TABLE_RESPONSE,
            MAX_SOURCE_BYTES,
            MAX_JSON_BYTES,
            Duration::from_secs(150),
            "PDF table extraction exceeded its limits or the PDF could not be read",
        ),
        Operation::Write => (
            worker_path()?,
            WORKBOOK_WRITE_REQUEST,
            WORKBOOK_RESPONSE,
            MAX_JSON_BYTES,
            MAX_WORKBOOK_BYTES,
            WORKER_TIMEOUT,
            "The local workbook could not be built",
        ),
        Operation::Read => (
            worker_path()?,
            WORKBOOK_READ_REQUEST,
            WORKBOOK_RESPONSE,
            MAX_WORKBOOK_BYTES,
            1024,
            WORKER_TIMEOUT,
            "Independent workbook readback failed",
        ),
    };
    if !(1..=max_input).contains(&payload.len()) {
        return Err(CoreError::InvalidAction(
            "The document helper input exceeds its byte limit".into(),
        ));
    }
    let _permit = timeout_at(
        Instant::now() + WORKER_TIMEOUT,
        DOCUMENT_WORKER_LIMIT.acquire(),
    )
    .await
    .map_err(|_| CoreError::Busy("The local document helper is busy".into()))?
    .map_err(|_| CoreError::ExecutorUnavailable("The local document helper is stopping".into()))?;
    let deadline = Instant::now() + timeout;
    let mut nonce = [0; 32];
    getrandom::fill(&mut nonce).map_err(|_| {
        CoreError::ExecutionFailed("Could not challenge the document helper".into())
    })?;
    let mut child = Command::new(executable)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| {
            CoreError::ExecutorUnavailable("Could not start the local document helper".into())
        })?;
    let pid = child.id().ok_or_else(invalid_response)?;
    let start = sage_host_memory::process_memory_snapshot(pid)
        .map_err(|_| invalid_response())?
        .map(|snapshot| snapshot.process_start_ticks);
    let work = async {
        let mut input = child.stdin.take().ok_or_else(invalid_response)?;
        input.write_all(magic).await?;
        input.write_all(&nonce).await?;
        input.write_u32(payload.len() as u32).await?;
        input.write_all(&Sha256::digest(payload)).await?;
        input.write_all(payload).await?;
        input.shutdown().await?;
        drop(input);

        let mut output = child.stdout.take().ok_or_else(invalid_response)?;
        let mut header = [0_u8; 45];
        output
            .read_exact(&mut header)
            .await
            .map_err(|_| invalid_response())?;
        let length =
            u32::from_be_bytes(header[41..45].try_into().expect("four-byte length")) as usize;
        if &header[..8] != response || header[8..40] != nonce || !(1..=max_output).contains(&length)
        {
            return Err(invalid_response());
        }
        let mut data = Zeroizing::new(vec![0; length]);
        output
            .read_exact(&mut data)
            .await
            .map_err(|_| invalid_response())?;
        if output.read(&mut [0]).await? != 0 || !child.wait().await?.success() {
            return Err(invalid_response());
        }
        if header[40] != 0 {
            return Err(CoreError::ExecutionFailed(failure.into()));
        }
        Ok(data)
    };
    let result = timeout_at(deadline, async {
        tokio::pin!(work);
        tokio::select! {
            biased;
            result = &mut work => result,
            budget = watch_memory_budget(pid, start, MAX_WORKER_MEMORY_BYTES) => {
                budget?;
                work.await
            }
        }
    })
    .await
    .unwrap_or_else(|_| Err(CoreError::Timeout(failure.into())));
    if result.is_err() {
        settle_failed_worker(&mut child).await;
    }
    result
}
