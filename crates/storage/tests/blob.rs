use flint_storage::{BlobStore, StoredBytes, StoredText};
use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
};

#[test]
fn utf8_limits_and_paged_read_are_independent_of_chunking() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path().join("桌面 工作区");
    let store = BlobStore::open(&dir)?;
    let chinese = "中".repeat(1365);
    for value in [String::new(), chinese.to_owned(), format!("{chinese}x")] {
        let StoredText::Inline(body) = store.put_text([Ok(&value)])? else {
            panic!("<=4096 must inline")
        };
        assert_eq!(body.as_str(), value);
    }
    assert_eq!(fs::read_dir(&dir)?.count(), 0);
    let StoredText::External { bytes, preview, .. } =
        store.put_text([Ok(chinese.as_str()), Ok("xx")])?
    else {
        panic!("4097 must offload");
    };
    assert_eq!(bytes, 4097);
    assert_eq!(preview.as_str(), format!("{chinese}x"));
    let input = format!("{chinese}🪨tail");
    let result = store.put_text([Ok(chinese.as_str()), Ok("🪨"), Ok("tail")])?;
    assert_eq!(result, store.put_text([Ok(&input)])?);
    let StoredText::External {
        hash,
        bytes,
        preview,
    } = result
    else {
        panic!("expected external")
    };
    assert_eq!(hash, blake3::hash(input.as_bytes()));
    assert_eq!(bytes, input.len() as u64);
    assert_eq!(preview.as_str(), chinese);
    assert_eq!(
        fs::read_dir(&dir)?
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false))
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with(".pending-"))
            .count(),
        2
    );
    let mut file = store.open_verified(hash)?;
    assert_eq!(file.stream_position()?, 0);
    file.seek(SeekFrom::End(-4))?;
    let mut tail = [0; 4];
    file.read_exact(&mut tail)?;
    assert_eq!(&tail, b"tail");
    Ok(())
}

#[test]
fn partial_write_cleans_up_and_corruption_is_not_reused() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let store = BlobStore::open(root.path())?;
    let input = "one\r\n".repeat(2000);
    let err = store
        .put_text([Ok(&input), Err(io::Error::other("source failed"))])
        .expect_err("cannot publish partial content");
    assert_eq!(err.to_string(), "source failed");
    assert_eq!(fs::read_dir(root.path())?.count(), 0);
    let StoredText::External { hash, preview, .. } = store.put_text([Ok(&input)])? else {
        panic!("expected external")
    };
    assert_eq!(preview.as_str(), "one\r\n".repeat(20));
    fs::write(root.path().join(hash.to_hex().as_str()), b"corrupt")?;
    assert_eq!(
        store.open_verified(hash).expect_err("corrupt read").kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        store
            .put_text([Ok(&input)])
            .expect_err("corrupt reuse")
            .kind(),
        io::ErrorKind::InvalidData
    );
    Ok(())
}

#[test]
fn bounded_range_read_returns_only_requested_bytes() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let store = BlobStore::open(root.path())?;
    let input = "0123456789".repeat(500);
    let StoredText::External { hash, bytes, .. } = store.put_text([Ok(&input)])? else {
        panic!("expected external")
    };
    assert_eq!(bytes, input.len() as u64);
    assert_eq!(store.read_range(hash, 17, 23)?, input.as_bytes()[17..40]);
    assert_eq!(store.read_range(hash, bytes - 3, 100)?, b"789");
    assert!(store.read_range(hash, bytes, 10)?.is_empty());
    assert!(store.read_range(hash, 0, 0).is_err());

    let mut verified = store.open_verified_blob(hash)?;
    assert_eq!(verified.hash(), hash);
    assert_eq!(verified.len(), bytes);
    assert!(!verified.is_empty());
    assert_eq!(verified.read_range(0, 10)?, b"0123456789");
    assert_eq!(verified.read_range(17, 23)?, input.as_bytes()[17..40]);
    assert_eq!(verified.read_range(bytes - 3, 100)?, b"789");
    assert!(verified.read_range(bytes, 10)?.is_empty());
    assert!(verified.read_range(0, 0).is_err());
    Ok(())
}

#[test]
fn binary_reader_preserves_exact_inline_and_external_boundaries() -> io::Result<()> {
    use std::io::Cursor;

    let root = tempfile::tempdir()?;
    let store = BlobStore::open(root.path())?;
    for size in [0, 4_095, 4_096] {
        let input = vec![0xff; size];
        let StoredBytes::Inline(output) = store.put_reader(Cursor::new(&input))? else {
            panic!("values through 4096 bytes must inline");
        };
        assert_eq!(output, input);
    }
    let input = (0..4_097).map(|n| (n % 256) as u8).collect::<Vec<_>>();
    let StoredBytes::External { hash, bytes } = store.put_reader(Cursor::new(&input))? else {
        panic!("4097 bytes must be external");
    };
    assert_eq!(bytes, input.len() as u64);
    let mut output = Vec::new();
    store.open_verified(hash)?.read_to_end(&mut output)?;
    assert_eq!(output, input);
    Ok(())
}

#[test]
fn concurrent_publishers_produce_one_verified_content() -> io::Result<()> {
    use std::sync::Arc;

    let root = tempfile::tempdir()?;
    let store = Arc::new(BlobStore::open(root.path())?);
    let input = Arc::new("并发内容\n".repeat(2_000));
    let mut workers = Vec::new();
    for _ in 0..4 {
        let store = Arc::clone(&store);
        let input = Arc::clone(&input);
        workers.push(std::thread::spawn(move || {
            store.put_text([Ok(input.as_str())])
        }));
    }
    let results = workers
        .into_iter()
        .map(|worker| worker.join().expect("publisher thread"))
        .collect::<io::Result<Vec<_>>>()?;
    let hashes = results
        .into_iter()
        .map(|result| match result {
            StoredText::External { hash, .. } => hash,
            StoredText::Inline(_) => panic!("expected external"),
        })
        .collect::<Vec<_>>();
    assert!(hashes.windows(2).all(|pair| pair[0] == pair[1]));
    let mut file = store.open_verified(hashes[0])?;
    let mut body = String::new();
    file.read_to_string(&mut body)?;
    assert_eq!(body, input.as_str());
    Ok(())
}
