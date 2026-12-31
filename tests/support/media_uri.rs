use std::path::PathBuf;

use cutline::export::delivery::decode_delivery_file_uri;

/// A drive URI starts with `/C:/`, while Windows filesystem calls expect `C:/`.
pub fn local_path(uri: &str) -> PathBuf {
    let decoded =
        decode_delivery_file_uri(uri).unwrap_or_else(|| panic!("invalid file URI: {uri}"));
    assert!(decoded.host.is_none(), "expected a local media file: {uri}");
    #[cfg(windows)]
    let path = decoded.windows_path().expect("absolute Windows drive URI");
    #[cfg(not(windows))]
    let path = decoded.path;
    let path = PathBuf::from(path);
    assert!(path.is_absolute(), "relative media path: {uri}");
    path
}
