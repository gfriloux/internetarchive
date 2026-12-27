use serde::{Deserialize, Serialize};
use snafu::{ResultExt, Snafu};
use std::{io::Read, path::PathBuf};
use urlencoding::encode;

/// Largest metadata (JSON) answer `Metadata::get` accepts: 64 MiB.
///
/// Only the metadata answer is capped, never file downloads. A typical item is a few KiB
/// (`QuakeIiiArenaDemo`, 7 files: 3.5 KiB) and one file entry weighs about 0.4 to 0.5 KiB,
/// so an item with 100 000 files is around 50 MiB. 64 MiB leaves room for such items
/// while still bounding the memory a hostile or broken server can make us allocate.
pub const MAX_METADATA_BYTES: u64 = 64 * 1024 * 1024;

const METADATA_BASE_URL: &str = "https://archive.org/metadata";

/// A file of an item, as announced by archive.org.
///
/// `name` comes from the archive.org API and is not sanitized: callers must validate it
/// (reject `..`, absolute paths and path separators) before building a path or a command
/// from it.
#[derive(Serialize, Deserialize, Debug)]
pub struct MetadataFile {
  pub name: String,
  pub source: String,
  pub format: String,
  pub mtime: Option<String>,
  pub size: Option<String>,
  pub md5: Option<String>,
  pub crc32: Option<String>,
  pub sha1: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct MetadataData {
  pub mediatype: String,
  pub title: String,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Metadata {
  #[serde(skip)]
  pub item: String,
  pub created: u64,
  pub d1: String,
  pub d2: String,
  pub dir: String,
  pub files: Vec<MetadataFile>,
  pub files_count: u64,
  pub item_last_updated: u64,
  pub item_size: u64,
  pub metadata: MetadataData,
  pub server: String,
  pub uniq: u64,
  pub workable_servers: Vec<String>,
}

#[derive(Debug, Snafu)]
pub enum Error {
  #[snafu(display("Failed to download {}: {}", filename.display(), source))]
  DownloadFailed {
    filename: PathBuf,
    source: reqwest::Error,
  },

  #[snafu(display("Failed to read the response from {}: {}", url, source))]
  TransferFailed { url: String, source: std::io::Error },

  #[snafu(display(
    "Metadata response from {} is larger than the {} bytes limit",
    url,
    limit
  ))]
  ResponseTooLarge { url: String, limit: u64 },

  /// archive.org answers that the item exists but is not readable (`"is_dark": true`).
  #[snafu(display("Item {} is restricted (dark): its files are not available", item))]
  ItemRestricted { item: String },

  #[snafu(display("Failed to read received data: {}", source))]
  ParseFailed { source: serde_json::Error },
  #[snafu(display("Failed find file: {}", filename))]
  FileNotFound { filename: String },
}

type Result<T, E = Error> = std::result::Result<T, E>;

/// Whether the answer is the reduced shape archive.org gives for a dark item.
/// A body that is not even valid JSON is left to the regular parse error.
fn is_dark(body: &[u8]) -> bool {
  #[derive(Deserialize)]
  struct Probe {
    #[serde(default)]
    is_dark: bool,
  }
  serde_json::from_slice::<Probe>(body).is_ok_and(|probe| probe.is_dark)
}

impl Metadata {
  /// Fetches the metadata of `item`.
  ///
  /// An answer larger than [`MAX_METADATA_BYTES`] is refused with
  /// [`Error::ResponseTooLarge`] instead of being buffered.
  pub fn get(item: &str) -> Result<Metadata> {
    Self::get_from(METADATA_BASE_URL, item, MAX_METADATA_BYTES)
  }

  fn get_from(base_url: &str, item: &str, max_bytes: u64) -> Result<Metadata> {
    let client = reqwest::blocking::Client::new();
    let url = format!("{}/{}", base_url, item);
    let res = client
      .get(&url)
      .send()
      .and_then(|r| r.error_for_status())
      .context(DownloadFailedSnafu {
        filename: PathBuf::from(&url),
      })?;
    if res.content_length().is_some_and(|len| len > max_bytes) {
      return Err(Error::ResponseTooLarge {
        url,
        limit: max_bytes,
      });
    }
    // The announced length can be absent or false: bound the read itself, one byte past the
    // limit being enough to tell that the body is too large.
    let mut body = Vec::new();
    res
      .take(max_bytes + 1)
      .read_to_end(&mut body)
      .context(TransferFailedSnafu { url: url.clone() })?;
    if body.len() as u64 > max_bytes {
      return Err(Error::ResponseTooLarge {
        url,
        limit: max_bytes,
      });
    }
    if is_dark(&body) {
      return Err(Error::ItemRestricted {
        item: item.to_string(),
      });
    }
    let mut metadata: Metadata = serde_json::from_slice(&body).context(ParseFailedSnafu)?;
    metadata.item = item.to_string();
    Ok(metadata)
  }

  pub fn torrent_url(&self) -> String {
    format!(
      "https://archive.org/download/{}/{}_archive.torrent",
      self.item, self.item
    )
  }

  pub fn file_exists(&self, filename: &str) -> bool {
    self.files.iter().any(|file| file.name == filename)
  }

  pub fn file_urls(&self, filename: &str) -> Result<Vec<String>> {
    if !self.file_exists(filename) {
      return Err(Error::FileNotFound {
        filename: filename.to_string(),
      });
    }
    let encoded = encode(filename);
    let mut servers = vec![self.d1.clone(), self.d2.clone()];
    for s in &self.workable_servers {
      if *s != self.d1 && *s != self.d2 {
        servers.push(s.clone());
      }
    }
    Ok(
      servers
        .into_iter()
        .map(|s| format!("https://{}{}/{}", s, self.dir, encoded))
        .collect(),
    )
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::{
    io::Write,
    net::{TcpListener, TcpStream},
    thread,
  };

  /// Serves `body` once over plain HTTP on localhost, with or without `Content-Length`,
  /// and returns the base URL to use with `get_from`.
  fn serve_once(body: Vec<u8>, announce_length: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
      let (mut stream, _) = listener.accept().unwrap();
      drain_request(&mut stream);
      let head = if announce_length {
        format!(
          "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
          body.len()
        )
      } else {
        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_string()
      };
      // The client may hang up as soon as it sees the limit exceeded.
      let _ = stream.write_all(head.as_bytes());
      let _ = stream.write_all(&body);
    });
    format!("http://{}/metadata", addr)
  }

  fn drain_request(stream: &mut TcpStream) {
    let mut seen = Vec::new();
    let mut byte = [0u8; 1];
    while !seen.ends_with(b"\r\n\r\n") {
      if stream.read(&mut byte).unwrap() == 0 {
        break;
      }
      seen.push(byte[0]);
    }
  }

  const SMALL_ITEM: &str = r#"{"created":1,"d1":"d1.example","d2":"d2.example","dir":"/1/items/x",
    "files":[],"files_count":0,"item_last_updated":1,"item_size":0,
    "metadata":{"mediatype":"software","title":"x"},"server":"d1.example","uniq":1,
    "workable_servers":[]}"#;

  #[test]
  fn body_within_limit_is_parsed() {
    for announce in [true, false] {
      let base = serve_once(SMALL_ITEM.as_bytes().to_vec(), announce);
      let metadata = Metadata::get_from(&base, "x", SMALL_ITEM.len() as u64).unwrap();
      assert_eq!(metadata.item, "x");
    }
  }

  #[test]
  fn announced_oversized_body_is_refused() {
    let base = serve_once(SMALL_ITEM.as_bytes().to_vec(), true);
    let err = Metadata::get_from(&base, "x", SMALL_ITEM.len() as u64 - 1).unwrap_err();
    assert!(matches!(err, Error::ResponseTooLarge { .. }), "{err}");
  }

  #[test]
  fn unannounced_oversized_body_is_refused() {
    let base = serve_once(SMALL_ITEM.as_bytes().to_vec(), false);
    let err = Metadata::get_from(&base, "x", SMALL_ITEM.len() as u64 - 1).unwrap_err();
    assert!(matches!(err, Error::ResponseTooLarge { .. }), "{err}");
    assert!(err.to_string().contains("larger than"), "{err}");
  }

  #[test]
  fn it_works() {
    let metadata = Metadata::get("QuakeIiiArenaDemo").unwrap();
    println!("{:#?}", metadata);
    let urls = metadata.file_urls("Q3ADemo.exe").unwrap();
    println!("URLs = {:#?}", urls);
  }

  #[test]
  fn torrent_url() {
    let metadata = Metadata::get("QuakeIiiArenaDemo").unwrap();
    let url = metadata.torrent_url();
    println!("Torrent URL = {}", url);
    assert_eq!(
      url,
      "https://archive.org/download/QuakeIiiArenaDemo/QuakeIiiArenaDemo_archive.torrent"
    );
  }

  #[test]
  fn dark_item_is_a_distinct_error() {
    let dark = r#"{"created":1,"d1":"","d2":"","dir":"","is_dark":true,
      "metadata":{"identifier":"x"}}"#;
    let base = serve_once(dark.as_bytes().to_vec(), true);
    let err = Metadata::get_from(&base, "x", MAX_METADATA_BYTES).unwrap_err();
    assert!(
      matches!(&err, Error::ItemRestricted { item } if item == "x"),
      "{err}"
    );
  }

  #[test]
  fn is_dark_false_is_not_restricted() {
    assert!(!is_dark(SMALL_ITEM.as_bytes()));
    assert!(!is_dark(br#"{"is_dark":false}"#));
    assert!(!is_dark(b"not json"));
    assert!(is_dark(br#"{"is_dark":true}"#));
  }

  // Offline tests: `fixtures/QuakeIiiArenaDemo.json` is a recorded answer of the metadata
  // endpoint (only the unused `reviews` key was removed).

  const QUAKE: &str = include_str!("fixtures/QuakeIiiArenaDemo.json");

  fn quake() -> Metadata {
    let mut metadata: Metadata = serde_json::from_str(QUAKE).unwrap();
    metadata.item = "QuakeIiiArenaDemo".to_string();
    metadata
  }

  #[test]
  fn recorded_answer_is_parsed() {
    let metadata = quake();
    assert_eq!(metadata.files.len(), 7);
    assert_eq!(metadata.files_count, 7);
    assert_eq!(metadata.dir, "/18/items/QuakeIiiArenaDemo");
    assert_eq!(metadata.metadata.mediatype, "software");
    let exe = metadata
      .files
      .iter()
      .find(|f| f.name == "Q3ADemo.exe")
      .unwrap();
    assert_eq!(exe.size.as_deref(), Some("48907862"));
    assert_eq!(
      exe.sha1.as_deref(),
      Some("95fb0e8f595506dd30b57635db151f2e0762be02")
    );
    // Entries without checksum or size must still parse.
    let xml = metadata
      .files
      .iter()
      .find(|f| f.name == "QuakeIiiArenaDemo_files.xml")
      .unwrap();
    assert!(xml.sha1.is_none() && xml.size.is_none());
  }

  #[test]
  fn get_from_serves_the_recorded_answer() {
    let base = serve_once(QUAKE.as_bytes().to_vec(), true);
    let metadata = Metadata::get_from(&base, "QuakeIiiArenaDemo", MAX_METADATA_BYTES).unwrap();
    assert_eq!(metadata.item, "QuakeIiiArenaDemo");
    assert!(metadata.file_exists("Q3ADemo.exe"));
  }

  #[test]
  fn torrent_link_is_built_from_the_item() {
    assert_eq!(
      quake().torrent_url(),
      "https://archive.org/download/QuakeIiiArenaDemo/QuakeIiiArenaDemo_archive.torrent"
    );
  }

  #[test]
  fn file_urls_lists_d1_then_d2_without_duplicates() {
    assert_eq!(
      quake().file_urls("Q3ADemo.exe").unwrap(),
      vec![
        "https://ia600105.us.archive.org/18/items/QuakeIiiArenaDemo/Q3ADemo.exe",
        "https://ia800105.us.archive.org/18/items/QuakeIiiArenaDemo/Q3ADemo.exe",
      ]
    );
  }

  #[test]
  fn file_urls_appends_extra_servers_and_encodes_the_name() {
    let mut metadata = quake();
    metadata.files[0].name = "a b/c#d.zip".to_string();
    metadata.workable_servers = vec![
      "ia600105.us.archive.org".to_string(),
      "dn1.example".to_string(),
    ];
    assert_eq!(
      metadata.file_urls("a b/c#d.zip").unwrap(),
      vec![
        "https://ia600105.us.archive.org/18/items/QuakeIiiArenaDemo/a%20b%2Fc%23d.zip",
        "https://ia800105.us.archive.org/18/items/QuakeIiiArenaDemo/a%20b%2Fc%23d.zip",
        "https://dn1.example/18/items/QuakeIiiArenaDemo/a%20b%2Fc%23d.zip",
      ]
    );
  }

  #[test]
  fn unknown_file_is_reported() {
    let metadata = quake();
    assert!(!metadata.file_exists("nope.bin"));
    assert!(
      matches!(metadata.file_urls("nope.bin"), Err(Error::FileNotFound { filename }) if filename == "nope.bin")
    );
  }

  #[test]
  fn malformed_answers_give_parse_failed() {
    let truncated = &QUAKE[..QUAKE.len() / 2];
    // `{}` is what archive.org really answers (HTTP 200) for an item that does not exist.
    for body in [truncated, "{}", "not json", "[]"] {
      let base = serve_once(body.as_bytes().to_vec(), true);
      let err = Metadata::get_from(&base, "x", MAX_METADATA_BYTES).unwrap_err();
      assert!(matches!(err, Error::ParseFailed { .. }), "{body:?}: {err}");
    }
  }

  #[test]
  fn http_error_gives_download_failed() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
      let (mut stream, _) = listener.accept().unwrap();
      drain_request(&mut stream);
      let _ = stream.write_all(
        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
      );
    });
    let err = Metadata::get_from(&format!("http://{}/metadata", addr), "x", 1024).unwrap_err();
    assert!(matches!(err, Error::DownloadFailed { .. }), "{err}");
  }
}
