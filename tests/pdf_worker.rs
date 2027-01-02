//! The real `ferrox-pdf-worker`, on files made here. Hostile ones must cost
//! the caller an error and some seconds, never its life.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ferrox_pdf::{extract, PdfError, PdfText, DEADLINE};

const WORKER: &str = env!("CARGO_BIN_EXE_ferrox-pdf-worker");

/// A PDF of these objects, numbered from 1, the first being the catalog, with
/// a correct cross-reference table and `trailer` added to its trailer.
fn pdf(objects: &[Vec<u8>], trailer: &str) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut at = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        at.push(out.len());
        writeln!(out, "{} 0 obj", i + 1).unwrap();
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    write!(out, "xref\n0 {}\n0000000000 65535 f \n", at.len() + 1).unwrap();
    for offset in at {
        writeln!(out, "{offset:010} 00000 n ").unwrap();
    }
    write!(
        out,
        "trailer\n<< /Size {} /Root 1 0 R {trailer} >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    )
    .unwrap();
    out
}

fn object(s: &str) -> Vec<u8> {
    s.as_bytes().to_vec()
}

fn stream(dictionary: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("<< {dictionary} /Length {} >>\nstream\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}

/// A document with one Helvetica page for each string.
fn document(pages: &[&str]) -> Vec<u8> {
    let kids: Vec<String> = (0..pages.len())
        .map(|i| format!("{} 0 R", 4 + 2 * i))
        .collect();
    let mut objects = vec![
        object("<< /Type /Catalog /Pages 2 0 R >>"),
        object(&format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            pages.len()
        )),
        object("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>"),
    ];
    for (i, text) in pages.iter().enumerate() {
        objects.push(object(&format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
            5 + 2 * i
        )));
        let content = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
        objects.push(stream("", content.as_bytes()));
    }
    pdf(&objects, "")
}

/// One page whose content is `content`, with `extra` objects from number 5.
fn one_page(resources: &str, content: Vec<u8>, extra: Vec<Vec<u8>>) -> Vec<u8> {
    let mut objects = vec![
        object("<< /Type /Catalog /Pages 2 0 R >>"),
        object("<< /Type /Pages /Kids [3 0 R] /Count 1 >>"),
        object(&format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << {resources} >> /Contents 4 0 R >>"
        )),
        content,
    ];
    objects.extend(extra);
    pdf(&objects, "")
}

/// A zlib stream of `mib` MiB of spaces. Compressing a gigabyte takes this
/// build half a minute, so one MiB is compressed and its blocks repeated: a
/// full flush leaves them depending on nothing before them.
fn spaces(mib: usize) -> Vec<u8> {
    use flate2::{Compress, Compression, FlushCompress};
    let mut block = Vec::with_capacity(1 << 20);
    Compress::new(Compression::fast(), false)
        .compress_vec(&vec![b' '; 1 << 20], &mut block, FlushCompress::Full)
        .unwrap();
    let mut out = vec![0x78, 0x01];
    for _ in 0..mib {
        out.extend_from_slice(&block);
    }
    // An empty last block, then the Adler-32 of `n` equal bytes.
    out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    let n = (mib as u64) << 20;
    let a = (1 + 32 * n) % 65521;
    let b = (n + 32 * (n * (n + 1) / 2 % 65521)) % 65521;
    out.extend_from_slice(&((b << 16 | a) as u32).to_be_bytes());
    out
}

#[test]
fn the_gigabyte_of_spaces_is_a_sound_stream() {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(&spaces(3)[..])
        .read_to_end(&mut out)
        .unwrap();
    assert!(out.len() == 3 << 20 && out.iter().all(|&b| b == b' '));
}

fn read(bytes: &[u8]) -> Result<PdfText, PdfError> {
    let started = Instant::now();
    let got = extract(Path::new(WORKER), bytes, &AtomicBool::new(false));
    let took = started.elapsed();
    assert!(took < DEADLINE + Duration::from_secs(5), "took {took:?}");
    got
}

#[test]
fn the_text_comes_back_page_by_page() {
    let got = read(&document(&["The first page", "The second page"])).unwrap();
    assert_eq!((got.total_pages, got.stopped), (2, None));
    assert!(got.pages[0].contains("The first page"), "{:?}", got.pages);
    assert!(got.pages[1].contains("The second page"), "{:?}", got.pages);
}

#[test]
fn a_page_with_no_text_is_called_scanned() {
    let bytes = one_page("", stream("", b"0 0 100 100 re f"), Vec::new());
    assert!(matches!(read(&bytes), Err(PdfError::NoText)));
}

#[test]
fn a_locked_file_is_called_password_protected_and_not_scanned() {
    // Password values that match no password, the empty one included.
    let lock = format!(
        "<< /Filter /Standard /V 1 /R 2 /O <{}> /U <{}> /P -4 >>",
        "11".repeat(32),
        "22".repeat(32)
    );
    let mut bytes = one_page("", stream("", b""), vec![object(&lock)]);
    let trailer = b"/Root 1 0 R ";
    let at = bytes
        .windows(trailer.len())
        .position(|w| w == trailer)
        .unwrap()
        + trailer.len();
    let id = "33".repeat(16);
    bytes.splice(
        at..at,
        format!("/Encrypt 5 0 R /ID [<{id}><{id}>]").into_bytes(),
    );
    let got = read(&bytes);
    assert!(matches!(got, Err(PdfError::Encrypted)), "{got:?}");
}

#[test]
fn a_truncated_or_garbage_file_is_an_error_or_what_could_be_saved() {
    let whole = document(&["kept", "lost"]);
    for bytes in [
        &whole[..whole.len() / 2],
        &whole[..60],
        &b"%PDF-1.7\n\x00\xff garbage"[..],
    ] {
        match read(bytes) {
            Ok(text) => assert!(text.pages.len() <= 2),
            Err(e) => assert!(
                matches!(
                    e,
                    PdfError::Damaged(_) | PdfError::NoText | PdfError::Stopped
                ),
                "{e:?}"
            ),
        }
    }
}

#[test]
fn a_form_that_draws_itself_costs_an_error_not_the_caller() {
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 10 10] \
         /Resources << /XObject << /X 5 0 R >> >>",
        b"/X Do",
    );
    let bytes = one_page("/XObject << /X 5 0 R >>", stream("", b"/X Do"), vec![form]);
    assert!(read(&bytes).is_err());
}

#[test]
fn a_parent_cycle_in_the_page_tree_is_answered_in_time() {
    let objects = [
        object("<< /Type /Catalog /Pages 2 0 R >>"),
        object("<< /Type /Pages /Parent 2 0 R /Kids [3 0 R] /Count 1 >>"),
        object("<< /Type /Page /Parent 3 0 R >>"),
    ];
    assert!(read(&pdf(&objects, "")).is_err());
}

#[test]
fn a_page_that_inflates_to_a_gigabyte_costs_an_error_not_the_caller() {
    let content = stream("/Filter /FlateDecode", &spaces(1024));
    let got = read(&one_page("", content, Vec::new()));
    assert!(got.is_err(), "{got:?}");
}

#[test]
fn a_worker_whose_parent_goes_quiet_exits_by_itself() {
    // Its input is never closed, as if ferrox had hung mid-write.
    let mut child = Command::new(WORKER)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take();
    let end = Instant::now() + DEADLINE + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > end {
            let _ = child.kill();
            panic!("the worker outlived its deadline");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(status.code(), Some(3));
    drop(stdin);
}
