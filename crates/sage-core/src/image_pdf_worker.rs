//! A path-free, one-shot exchange with the bundled sandboxed PDF helper.
//!
//! A successful build returns bytes only. A fresh process renders those
//! bytes and checks every page against the ordered original images.

use zeroize::Zeroizing;

use crate::CoreResult;

pub(crate) const MAX_IMAGES: usize = 64;
pub(crate) const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
pub(crate) const MAX_TOTAL_IMAGE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_PDF_BYTES: usize = 128 * 1024 * 1024;

pub(crate) fn is_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        super::ocr_worker_path().is_ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub(crate) async fn compose(images: &[Zeroizing<Vec<u8>>]) -> CoreResult<Zeroizing<Vec<u8>>> {
    #[cfg(target_os = "macos")]
    {
        macos::compose(images).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = images;
        Err(crate::CoreError::ExecutorUnavailable(
            "Image PDF assembly requires the macOS PDF helper".into(),
        ))
    }
}

pub(crate) async fn verify(images: &[Zeroizing<Vec<u8>>], pdf: &[u8]) -> CoreResult<u32> {
    #[cfg(target_os = "macos")]
    {
        macos::verify(images, pdf).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (images, pdf);
        Err(crate::CoreError::ExecutorUnavailable(
            "Image PDF verification requires the macOS PDF helper".into(),
        ))
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::process::Stdio;

    use serde::Deserialize;
    use tokio::{
        io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
        process::Command,
        time::{Instant, timeout_at},
    };

    use crate::CoreError;

    use super::*;
    use crate::document_worker_process::{
        DOCUMENT_WORKER_LIMIT, MAX_WORKER_MEMORY_BYTES, WORKER_TIMEOUT, ocr_worker_path,
        settle_failed_worker, watch_memory_budget,
    };

    const REQUEST_MAGIC: &[u8; 8] = b"SAGEIPQ1";
    const RESPONSE_MAGIC: &[u8; 8] = b"SAGEIPR1";
    const MAX_VERDICT_BYTES: usize = 128;
    const MAX_FAILURE_BYTES: usize = 1024;
    const RESPONSE_HEADER_BYTES: usize = 45;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Verification {
        page_count: u32,
    }

    pub(super) async fn compose(images: &[Zeroizing<Vec<u8>>]) -> CoreResult<Zeroizing<Vec<u8>>> {
        let pdf = run_worker(images, None).await?;
        if !pdf.starts_with(b"%PDF-") {
            return Err(CoreError::VerificationFailed(
                "The PDF helper did not return a PDF".into(),
            ));
        }
        Ok(pdf)
    }

    pub(super) async fn verify(images: &[Zeroizing<Vec<u8>>], pdf: &[u8]) -> CoreResult<u32> {
        if pdf.len() > MAX_PDF_BYTES || !pdf.starts_with(b"%PDF-") {
            return Err(CoreError::VerificationFailed(
                "The assembled PDF is missing, invalid or exceeds 128 MiB".into(),
            ));
        }
        let verdict = run_worker(images, Some(pdf)).await?;
        verified_page_count(&verdict, images.len())
    }

    fn verified_page_count(verdict: &[u8], expected: usize) -> CoreResult<u32> {
        let result: Verification = serde_json::from_slice(verdict).map_err(|_| {
            CoreError::VerificationFailed("The PDF helper returned an invalid verdict".into())
        })?;
        if result.page_count as usize != expected {
            return Err(CoreError::VerificationFailed(
                "The PDF page count differs from the reviewed image count".into(),
            ));
        }
        Ok(result.page_count)
    }

    async fn run_worker(
        images: &[Zeroizing<Vec<u8>>],
        pdf: Option<&[u8]>,
    ) -> CoreResult<Zeroizing<Vec<u8>>> {
        if !(1..=MAX_IMAGES).contains(&images.len())
            || images
                .iter()
                .any(|image| !(1..=MAX_IMAGE_BYTES).contains(&image.len()))
            || images.iter().map(|image| image.len()).sum::<usize>() > MAX_TOTAL_IMAGE_BYTES
        {
            return Err(CoreError::InvalidAction(
                "Image PDF assembly accepts 1 to 64 images, up to 20 MiB each and 64 MiB total"
                    .into(),
            ));
        }
        let worker_path = ocr_worker_path()?;
        let deadline = Instant::now() + WORKER_TIMEOUT;
        let _permit = timeout_at(deadline, DOCUMENT_WORKER_LIMIT.acquire())
            .await
            .map_err(|_| CoreError::Busy("The document helper is busy".into()))?
            .map_err(|_| {
                CoreError::ExecutorUnavailable("The document helper is stopping".into())
            })?;

        let mut nonce = [0_u8; 32];
        getrandom::fill(&mut nonce).map_err(|_| {
            CoreError::ExecutionFailed("PDF helper challenge could not be created".into())
        })?;
        let mut child = Command::new(worker_path)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| {
                CoreError::ExecutorUnavailable("The local PDF helper could not be started".into())
            })?;
        let process_id = child.id().ok_or_else(|| {
            CoreError::ExecutorUnavailable("The PDF helper has no process identity".into())
        })?;
        let process_start = sage_host_memory::process_memory_snapshot(process_id)
            .map_err(|_| {
                CoreError::ExecutorUnavailable(
                    "The PDF helper identity could not be observed".into(),
                )
            })?
            .map(|snapshot| snapshot.process_start_ticks);
        let verifying = pdf.is_some();
        let work = async {
            let mut stdin = child.stdin.take().ok_or_else(input_failed)?;
            async {
                stdin.write_all(REQUEST_MAGIC).await?;
                stdin.write_all(&nonce).await?;
                stdin.write_u8(u8::from(verifying)).await?;
                stdin.write_u16(images.len() as u16).await?;
                for image in images {
                    stdin.write_u32(image.len() as u32).await?;
                    stdin.write_all(image).await?;
                }
                if let Some(pdf) = pdf {
                    stdin.write_u32(pdf.len() as u32).await?;
                    stdin.write_all(pdf).await?;
                }
                stdin.shutdown().await
            }
            .await
            .map_err(|_| input_failed())?;
            drop(stdin);

            let mut stdout = child.stdout.take().ok_or_else(output_invalid)?;
            let (worker_status, payload) = read_response(&mut stdout, &nonce, verifying).await?;
            let exit = child.wait().await.map_err(|_| output_invalid())?;
            if worker_status != 0 {
                return Err(if verifying {
                    CoreError::VerificationFailed(
                        "The assembled PDF did not match the ordered source images".into(),
                    )
                } else {
                    CoreError::ExecutionFailed(
                        "The PDF helper could not assemble the reviewed images".into(),
                    )
                });
            }
            if !exit.success() {
                return Err(CoreError::ExecutionFailed(
                    "The PDF helper exited before completing the operation".into(),
                ));
            }
            Ok(payload)
        };
        let result = timeout_at(deadline, async {
            tokio::pin!(work);
            tokio::select! {
                biased;
                result = &mut work => result,
                budget = watch_memory_budget(process_id, process_start, MAX_WORKER_MEMORY_BYTES) => {
                    budget?;
                    work.await
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            Err(CoreError::Timeout(
                "Image PDF assembly or verification exceeded its deadline".into(),
            ))
        });
        if result.is_err() {
            settle_failed_worker(&mut child).await;
        }
        result
    }

    async fn read_response(
        reader: &mut (impl AsyncRead + Unpin),
        nonce: &[u8; 32],
        verifying: bool,
    ) -> CoreResult<(u8, Zeroizing<Vec<u8>>)> {
        let mut header = [0_u8; RESPONSE_HEADER_BYTES];
        reader
            .read_exact(&mut header)
            .await
            .map_err(|_| output_invalid())?;
        if &header[..8] != RESPONSE_MAGIC || header[8..40] != *nonce {
            return Err(output_invalid());
        }
        let length =
            u32::from_be_bytes(header[41..45].try_into().map_err(|_| output_invalid())?) as usize;
        let limit = match header[40] {
            0 if length != 0 && verifying => MAX_VERDICT_BYTES,
            0 if length != 0 => MAX_PDF_BYTES,
            1 => MAX_FAILURE_BYTES,
            _ => return Err(output_invalid()),
        };
        if length > limit {
            return Err(output_invalid());
        }
        let mut payload = Zeroizing::new(vec![0_u8; length]);
        reader
            .read_exact(&mut payload)
            .await
            .map_err(|_| output_invalid())?;
        let mut trailing = [0_u8; 1];
        if reader
            .read(&mut trailing)
            .await
            .map_err(|_| output_invalid())?
            != 0
        {
            return Err(output_invalid());
        }
        Ok((header[40], payload))
    }

    fn input_failed() -> CoreError {
        CoreError::ExecutionFailed("The PDF helper input was interrupted".into())
    }

    fn output_invalid() -> CoreError {
        CoreError::VerificationFailed("The PDF helper response was incomplete or invalid".into())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn response(nonce: &[u8; 32], payload: &[u8]) -> Vec<u8> {
            let mut wire = RESPONSE_MAGIC.to_vec();
            wire.extend(nonce);
            wire.push(0);
            wire.extend((payload.len() as u32).to_be_bytes());
            wire.extend(payload);
            wire
        }

        #[tokio::test]
        async fn image_pdf_worker_verdict_requires_exact_identity_and_frame() {
            let nonce = [37; 32];
            let payload = br#"{"page_count":3}"#;
            let wire = response(&nonce, payload);
            let (status, decoded) = read_response(&mut wire.as_slice(), &nonce, true)
                .await
                .unwrap();
            assert_eq!(status, 0);
            assert_eq!(decoded.as_slice(), payload);
            assert!(
                read_response(&mut wire.as_slice(), &[42; 32], true)
                    .await
                    .is_err()
            );
            assert!(
                read_response(&mut &wire[..wire.len() - 1], &nonce, true)
                    .await
                    .is_err()
            );
            let mut trailing = wire;
            trailing.push(0);
            assert!(
                read_response(&mut trailing.as_slice(), &nonce, true)
                    .await
                    .is_err()
            );

            let excessive = response(&nonce, &[0; MAX_VERDICT_BYTES + 1]);
            assert!(
                read_response(&mut excessive.as_slice(), &nonce, true)
                    .await
                    .is_err()
            );
        }

        #[test]
        fn image_pdf_worker_verdict_requires_exact_page_count() {
            assert_eq!(verified_page_count(br#"{"page_count":3}"#, 3).unwrap(), 3);
            assert!(verified_page_count(br#"{"page_count":3}"#, 4).is_err());
            assert!(verified_page_count(br#"{"page_count":3,"verified":true}"#, 3).is_err());
        }
    }
}
