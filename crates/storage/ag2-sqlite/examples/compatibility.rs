//! Round-trip probe for tests/compatibility/compare_sqlite.py.
use ag2_core::KnowledgeStore;
use ag2_sqlite::SqliteKnowledgeStore;
use serde_json::json;
use std::{env, fs::File, io, path::PathBuf};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = PathBuf::from(
        env::args_os()
            .nth(1)
            .ok_or("supply the fixture directory")?,
    );
    let cloned = dir.join("copy.db");
    io::copy(
        &mut File::open(dir.join("python.db"))?,
        &mut File::create_new(&cloned)?,
    )?;
    let db = SqliteKnowledgeStore::open(&cloned).await?;
    let key = "слова/%_/hello";
    let original = String::from_utf8(db.get(key).await?.ok_or("missing fixture")?)?;
    let range = String::from_utf8(db.read_range(key, 0, Some(4)).await?)?;
    let before = db.list_versions_under("/").await?;
    let offset = db.append(key, " + Rust".as_bytes()).await?;
    db.delete("/слова/%_/obsolete").await?;
    db.put("/rust", "привет".as_bytes()).await?;
    let fresh_path = dir.join("rust.db");
    File::create_new(&fresh_path)?;
    let fresh = SqliteKnowledgeStore::open(&fresh_path).await?;
    fresh.put("from/rust", "ёж".as_bytes()).await?;
    fresh.append("from/rust", b"!").await?;
    println!(
        "{}",
        json!({
            "original": original,
            "range": range,
            "offset": offset,
            "children": db.list("/слова/%_").await?,
            "before": before,
            "after": db.list_versions_under("/").await?,
        })
    );
    Ok(())
}
