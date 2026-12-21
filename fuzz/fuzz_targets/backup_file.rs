//! Reads an arbitrary backup file. Reading may fail, but must not panic; a
//! file that reads to its end must be exactly what the writer makes of its
//! keys.
#![no_main]

use libfuzzer_sys::fuzz_target;
use minikv::backup::{BackupReader, BackupWriter, MAGIC, VERSION};

fuzz_target!(|body: &[u8]| {
    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(&VERSION.to_le_bytes());
    bytes.extend_from_slice(body);

    let Ok(mut reader) = BackupReader::new(bytes.as_slice()) else {
        return;
    };
    let mut keys = Vec::new();
    loop {
        match reader.next_key() {
            Ok(Some(key)) => keys.push(key),
            Ok(None) => break,
            Err(_) => return,
        }
    }
    let mut writer = BackupWriter::new(Vec::new()).expect("write to memory");
    for (key, value) in &keys {
        writer.add(key, value).expect("a key that was read");
    }
    let (written, _) = writer.finish().expect("write to memory");
    assert_eq!(written, bytes);
});
