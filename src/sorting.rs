use std::path::PathBuf;

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Part {
    Number(usize, String),
    Text(String),
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct NaturalKey(Vec<Part>, String);

pub fn natural_key(value: &str) -> NaturalKey {
    let folded = value.to_lowercase();
    let bytes = folded.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        let numeric = bytes[start].is_ascii_digit();
        let mut end = start + 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() == numeric {
            end += 1;
        }
        let chunk = &folded[start..end];
        if numeric {
            // Compara por longitud y dígitos para evitar desbordamientos con números largos.
            let significant = chunk.trim_start_matches('0');
            parts.push(Part::Number(significant.len(), significant.to_owned()));
        } else {
            parts.push(Part::Text(chunk.to_owned()));
        }
        start = end;
    }
    NaturalKey(parts, folded)
}

pub fn sort_paths(paths: &mut [PathBuf]) {
    paths.sort_by_cached_key(|path| {
        let components: Vec<_> = path.components().collect();
        components.iter().enumerate().map(|(index, component)| {
            (index + 1 == components.len(), natural_key(&component.as_os_str().to_string_lossy()))
        }).collect::<Vec<_>>()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbered_tracks_sort_by_value_and_handle_multiple_numbers() {
        let mut names = vec!["100.mp3", "12.mp3", "1.mp3", "10.mp3", "2.mp3", "11.mp3", "4.mp3", "3.mp3"];
        names.sort_by_cached_key(|name| natural_key(name));
        assert_eq!(names, ["1.mp3", "2.mp3", "3.mp3", "4.mp3", "10.mp3", "11.mp3", "12.mp3", "100.mp3"]);
        assert!(natural_key("Disc 2 Track 9.flac") < natural_key("disc 2 track 10.flac"));
        assert!(natural_key("Disc 2 Track 100.flac") < natural_key("Disc 10 Track 1.flac"));
    }

    #[test]
    fn handles_padding_unicode_case_and_numbers_larger_than_integers() {
        assert!(natural_key("Épisode 2") < natural_key("épisode 10"));
        assert!(natural_key("track 02") < natural_key("Track 2"));
        assert!(natural_key("track 0002a") < natural_key("track 2b"));
        assert!(natural_key("9999999999999999999999999999999999999999")
            < natural_key("10000000000000000000000000000000000000000"));
        assert_eq!(natural_key("ALBUM 1"), natural_key("album 1"));
    }

    #[test]
    fn folder_queue_paths_have_natural_disc_and_track_order() {
        let mut paths: Vec<PathBuf> = ["/music/a.mp3", "/music/Disc 10/1.mp3", "/music/Disc 2/10.mp3", "/music/Disc 2/2.mp3"]
            .into_iter().map(PathBuf::from).collect();
        sort_paths(&mut paths);
        assert_eq!(paths, [PathBuf::from("/music/Disc 2/2.mp3"), PathBuf::from("/music/Disc 2/10.mp3"), PathBuf::from("/music/Disc 10/1.mp3"), PathBuf::from("/music/a.mp3")]);
    }
}
