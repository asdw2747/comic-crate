use comic_crate::comic_archive;
use comic_crate::convert::{convert_image_pages, ImagePageInput};
use comic_crate::model::{ConvertOptions, ImageOutputMode};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use zip::ZipArchive;

fn write_png(path: &Path, color: [u8; 3]) {
    let image = image::RgbImage::from_pixel(4, 4, image::Rgb(color));
    image.save(path).unwrap();
}

fn write_jpeg(path: &Path, color: [u8; 3]) {
    let image = image::RgbImage::from_pixel(4, 4, image::Rgb(color));
    image.save(path).unwrap();
}

fn write_webp(path: &Path, color: [u8; 3]) {
    let mut rgba = Vec::new();
    for _ in 0..(4 * 4) {
        rgba.extend_from_slice(&[color[0], color[1], color[2], 255]);
    }
    let bytes = webp::Encoder::from_rgba(&rgba, 4, 4)
        .encode_lossless()
        .to_vec();
    fs::write(path, bytes).unwrap();
}

fn read_zip(path: &Path) -> Vec<(String, Vec<u8>)> {
    let mut archive = ZipArchive::new(File::open(path).unwrap()).unwrap();
    let mut entries = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        let name = entry.name().unwrap().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        entries.push((name, bytes));
    }
    entries
}

fn page(path: &Path, name: &str) -> ImagePageInput {
    ImagePageInput {
        path: path.to_path_buf(),
        name: name.to_owned(),
    }
}

#[test]
fn custom_order_is_preserved_and_original_bytes_pass_through() {
    let dir = tempfile::tempdir().unwrap();
    let webp_path = dir.path().join("middle.webp");
    let png_path = dir.path().join("first.png");
    let jpeg_path = dir.path().join("last.jpg");
    write_webp(&webp_path, [200, 20, 20]);
    write_png(&png_path, [20, 200, 20]);
    write_jpeg(&jpeg_path, [20, 20, 200]);

    let output = dir.path().join("ordered.cbz");
    let pages = vec![
        page(&webp_path, "middle.webp"),
        page(&png_path, "first.png"),
        page(&jpeg_path, "last.jpg"),
    ];
    let cancel = AtomicBool::new(false);
    let outcome = convert_image_pages(
        "Ordered Test",
        &pages,
        &output,
        &ConvertOptions::default(),
        &cancel,
        &|_, _| {},
    )
    .unwrap();

    assert_eq!(outcome.total_pages, 3);
    assert_eq!(outcome.extracted_pages, 3);
    assert!(output.exists());

    let entries = read_zip(&output);
    assert_eq!(entries.len(), 4, "ComicInfo plus three pages");
    assert_eq!(entries[0].0, "ComicInfo.xml");
    let comic_info = String::from_utf8(entries[0].1.clone()).unwrap();
    assert!(comic_info.contains("<Title>Ordered Test</Title>"));
    assert!(comic_info.contains("<PageCount>3</PageCount>"));

    assert_eq!(entries[1].0, "001_middle.webp");
    assert_eq!(entries[2].0, "002_first.png");
    assert_eq!(entries[3].0, "003_last.jpg");
    assert_eq!(entries[1].1, fs::read(&webp_path).unwrap());
    assert_eq!(entries[2].1, fs::read(&png_path).unwrap());
    assert_eq!(entries[3].1, fs::read(&jpeg_path).unwrap());

    // The built-in CBZ reader keeps image entries sorted naturally by name.
    let mut reader_order: Vec<String> = entries
        .iter()
        .filter(|(name, _)| comic_archive::is_image_name(name))
        .map(|(name, _)| name.clone())
        .collect();
    reader_order.sort_by(|left, right| comic_archive::natural_cmp(left, right));
    assert_eq!(
        reader_order,
        vec![
            "001_middle.webp".to_owned(),
            "002_first.png".to_owned(),
            "003_last.jpg".to_owned()
        ]
    );
}

#[test]
fn reencode_modes_process_composer_pages() {
    let dir = tempfile::tempdir().unwrap();
    let png_path = dir.path().join("scan.png");
    let jpeg_path = dir.path().join("scan2.jpg");
    write_png(&png_path, [10, 20, 30]);
    write_jpeg(&jpeg_path, [40, 50, 60]);

    let output = dir.path().join("reencoded.cbz");
    let pages = vec![page(&png_path, "scan.png"), page(&jpeg_path, "scan2.jpg")];
    let options = ConvertOptions {
        image_mode: ImageOutputMode::PngBest,
        comic_info: false,
        ..ConvertOptions::default()
    };
    let cancel = AtomicBool::new(false);
    convert_image_pages("Reencoded", &pages, &output, &options, &cancel, &|_, _| {}).unwrap();

    let entries = read_zip(&output);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0, "001_scan.png");
    assert_eq!(entries[1].0, "002_scan2.png");
    for (_, bytes) in entries {
        let image = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(image.dimensions(), (4, 4));
    }
}

#[test]
fn numeric_source_names_become_plain_sequential_entries() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("10.png");
    let second = dir.path().join("2.png");
    write_png(&first, [1, 2, 3]);
    write_png(&second, [4, 5, 6]);

    let output = dir.path().join("numeric.cbz");
    let pages = vec![page(&second, "2.png"), page(&first, "10.png")];
    let options = ConvertOptions {
        comic_info: false,
        ..ConvertOptions::default()
    };
    let cancel = AtomicBool::new(false);
    convert_image_pages("Numeric", &pages, &output, &options, &cancel, &|_, _| {}).unwrap();

    let entries = read_zip(&output);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0, "001.png");
    assert_eq!(entries[1].0, "002.png");
    assert_eq!(entries[0].1, fs::read(&second).unwrap());
    assert_eq!(entries[1].1, fs::read(&first).unwrap());
}

#[test]
fn corrupt_page_aborts_export_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.png");
    let bad = dir.path().join("bad.png");
    write_png(&good, [1, 2, 3]);
    fs::write(&bad, b"not an image").unwrap();

    let output = dir.path().join("broken.cbz");
    let pages = vec![page(&good, "good.png"), page(&bad, "bad.png")];
    let cancel = AtomicBool::new(false);
    let error = convert_image_pages(
        "Broken",
        &pages,
        &output,
        &ConvertOptions::default(),
        &cancel,
        &|_, _| {},
    )
    .unwrap_err();

    assert!(error.contains("Page 2"), "unexpected error: {error}");
    assert!(error.contains("bad.png"), "unexpected error: {error}");
    assert!(!output.exists(), "no partial archive may remain");
    assert!(
        !dir.path()
            .read_dir()
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().contains(".tmp-")),
        "temporary archive must be cleaned up"
    );
}
