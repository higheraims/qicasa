use std::path::Path;

fn main() {
    check_face_models();
    build_geonames();
}

/// Compiles GeoNames `data/cities1000.txt` + `data/admin1CodesASCII.txt`
/// (fetched by scripts/fetch-geonames.sh, gitignored) into the binary table
/// `geonames.rs` embeds -- see that module's doc for the layout. Absent
/// inputs produce an empty table and a warning, not a failure: place names
/// are a nicety, the face models are not.
fn build_geonames() {
    use std::collections::HashMap;
    use std::io::Write;

    let cities = Path::new("data/cities1000.txt");
    let admin1 = Path::new("data/admin1CodesASCII.txt");
    println!("cargo:rerun-if-changed={}", cities.display());
    println!("cargo:rerun-if-changed={}", admin1.display());
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("cities.bin");

    let mut records: Vec<(f32, f32, [u8; 2], String, String)> = Vec::new();
    if cities.exists() {
        // admin1CodesASCII.txt: "CC.ADM1<tab>name<tab>asciiname<tab>geonameid"
        let mut admin_names: HashMap<String, String> = HashMap::new();
        if let Ok(text) = std::fs::read_to_string(admin1) {
            for line in text.lines() {
                let mut it = line.split('\t');
                if let (Some(code), Some(name)) = (it.next(), it.next()) {
                    admin_names.insert(code.to_string(), name.to_string());
                }
            }
        }
        // cities1000.txt columns (readme.txt): 0 geonameid, 1 name, 2 asciiname,
        // 3 alternatenames, 4 latitude, 5 longitude, 6 feature class,
        // 7 feature code, 8 country code, 9 cc2, 10 admin1 code, ...
        let text = std::fs::read_to_string(cities).expect("read data/cities1000.txt");
        for line in text.lines() {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() < 11 {
                continue;
            }
            let (Ok(lat), Ok(lon)) = (cols[4].parse::<f32>(), cols[5].parse::<f32>()) else { continue };
            let cc = cols[8].as_bytes();
            if cc.len() != 2 {
                continue;
            }
            let admin = admin_names
                .get(&format!("{}.{}", cols[8], cols[10]))
                .cloned()
                .unwrap_or_default();
            records.push((lat, lon, [cc[0], cc[1]], cols[1].to_string(), admin));
        }
        records.sort_by(|a, b| a.0.total_cmp(&b.0));
    } else {
        println!(
            "cargo:warning=no data/cities1000.txt: place names disabled (run scripts/fetch-geonames.sh)"
        );
    }

    let mut bytes: Vec<u8> = Vec::with_capacity(records.len() * 48 + 4);
    bytes.extend((records.len() as u32).to_le_bytes());
    for (lat, lon, cc, name, admin) in &records {
        let name = &name.as_bytes()[..name.len().min(u16::MAX as usize)];
        let admin = &admin.as_bytes()[..admin.len().min(u16::MAX as usize)];
        bytes.extend(lat.to_le_bytes());
        bytes.extend(lon.to_le_bytes());
        bytes.extend(cc);
        bytes.extend((name.len() as u16).to_le_bytes());
        bytes.extend(name);
        bytes.extend((admin.len() as u16).to_le_bytes());
        bytes.extend(admin);
    }
    let mut f = std::fs::File::create(&out).expect("create cities.bin");
    f.write_all(&bytes).expect("write cities.bin");
}

/// The face pass embeds both ONNX models with `include_bytes!` (faces/engine.rs)
/// rather than shipping a resource directory. A missing model would otherwise
/// surface as an opaque `include_bytes!` compile error deep in that file, so
/// check for both here and name the fix.
fn check_face_models() {
    let models_dir = Path::new("models");
    for name in ["face_detection_yunet_2023mar.onnx", "face_recognition_sface_2021dec.onnx"] {
        let path = models_dir.join(name);
        println!("cargo:rerun-if-changed={}", path.display());
        if !path.exists() {
            panic!("missing {}: run scripts/fetch-models.sh", path.display());
        }
    }
}
