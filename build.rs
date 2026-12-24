// Embeds the application manifest (modern control styling, per-monitor DPI
// scaling, long paths), the icon and the name Windows shows for the program.
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    embed_manifest::embed_manifest(embed_manifest::new_manifest("Ledge")).expect("unable to embed manifest");

    // The first is the program's own icon; app.rs loads the others by number.
    let icons = ["ledge", "ledge-dark", "ledge-light"]
        .map(|name| std::fs::read(format!("assets/{name}.ico")).expect("unable to read an icon"));
    let file = Path::new(&std::env::var_os("OUT_DIR").unwrap()).join("resources.o");
    std::fs::write(&file, object(&resources(&icons))).expect("unable to write resources");
    println!("cargo:rustc-link-arg-bins={}", file.display());
}

/// (type, id, data), ordered by type and id as Windows requires.
fn resources(icons: &[Vec<u8>]) -> Vec<(u32, u32, Vec<u8>)> {
    let (mut images, mut groups) = (Vec::new(), Vec::new());
    for (n, ico) in icons.iter().enumerate() {
        let u32_at = |at: usize| u32::from_le_bytes(ico[at..at + 4].try_into().unwrap()) as usize;
        let mut group = ico[..6].to_vec();
        for i in 0..u16::from_le_bytes([ico[4], ico[5]]) as usize {
            let at = 6 + 16 * i;
            let (size, start) = (u32_at(at + 8), u32_at(at + 12));
            let id = images.len() as u32 + 1;
            images.push((3, id, ico[start..start + size].to_vec()));
            group.extend(&ico[at..at + 12]);
            group.extend((id as u16).to_le_bytes());
        }
        groups.push((14, n as u32 + 1, group));
    }
    images.append(&mut groups);
    images.push((16, 1, version()));
    images
}

fn wide(s: &str) -> Vec<u8> {
    s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// One node of a version resource.
fn node(name: &str, text: bool, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let pad = |v: &mut Vec<u8>| v.resize(v.len().next_multiple_of(4), 0);
    let mut v = vec![0; 6];
    v.extend(wide(name));
    pad(&mut v);
    v.extend(value);
    for child in children {
        pad(&mut v);
        v.extend(child);
    }
    let size = v.len() as u16;
    v[0..2].copy_from_slice(&size.to_le_bytes());
    let len = if text { value.len() / 2 } else { value.len() } as u16;
    v[2..4].copy_from_slice(&len.to_le_bytes());
    v[4] = text as u8;
    v
}

fn version() -> Vec<u8> {
    let part = |name: &str| std::env::var(name).unwrap().parse::<u32>().unwrap();
    let (a, b, c) = (part("CARGO_PKG_VERSION_MAJOR"), part("CARGO_PKG_VERSION_MINOR"), part("CARGO_PKG_VERSION_PATCH"));
    let (high, low) = (a << 16 | b, c << 16);
    let fixed: Vec<u8> = [0xFEEF04BD, 0x10000, high, low, high, low, 0x3F, 0, 0x40004, 1, 0, 0, 0]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let number = format!("{a}.{b}.{c}");
    let strings: Vec<_> = [
        ("FileDescription", "Ledge"),
        ("FileVersion", &number),
        ("InternalName", "ledge"),
        ("OriginalFilename", "ledge.exe"),
        ("ProductName", "Ledge"),
        ("ProductVersion", &number),
    ]
    .iter()
    .map(|(k, v)| node(k, true, &wide(v), &[]))
    .collect();
    let table = node("StringFileInfo", true, &[], &[node("040904B0", true, &[], &strings)]);
    let language = node("Translation", false, &[0x09, 0x04, 0xB0, 0x04], &[]);
    node("VS_VERSION_INFO", false, &fixed, &[table, node("VarFileInfo", true, &[], &[language])])
}

/// An object file with one resource section, which any linker can take.
fn object(items: &[(u32, u32, Vec<u8>)]) -> Vec<u8> {
    let mut types: Vec<u32> = items.iter().map(|i| i.0).collect();
    types.dedup();
    let dir = |n: usize| 16 + 8 * n;
    let count = |t: u32| items.iter().filter(|i| i.0 == t).count();
    // Laid out as: types, ids per type, languages per item, entries, data.
    let ids_at = dir(types.len());
    let langs_at = ids_at + types.iter().map(|&t| dir(count(t))).sum::<usize>();
    let entries_at = langs_at + items.len() * dir(1);
    let data_at = entries_at + items.len() * 16;

    let mut s: Vec<u8> = Vec::new();
    let put = |s: &mut Vec<u8>, values: &[u32]| values.iter().for_each(|v| s.extend(v.to_le_bytes()));
    let head = |s: &mut Vec<u8>, n: usize| put(s, &[0, 0, 0, (n as u32) << 16]);
    const SUB: u32 = 0x8000_0000;
    head(&mut s, types.len());
    let mut at = ids_at;
    for &t in &types {
        put(&mut s, &[t, SUB | at as u32]);
        at += dir(count(t));
    }
    let mut n = 0;
    for &t in &types {
        head(&mut s, count(t));
        for item in items.iter().filter(|i| i.0 == t) {
            put(&mut s, &[item.1, SUB | (langs_at + n * dir(1)) as u32]);
            n += 1;
        }
    }
    for i in 0..items.len() {
        head(&mut s, 1);
        put(&mut s, &[0x409, (entries_at + i * 16) as u32]);
    }
    let mut at = data_at;
    for item in items {
        put(&mut s, &[at as u32, item.2.len() as u32, 0, 0]);
        at += item.2.len().next_multiple_of(8);
    }
    for item in items {
        s.extend(&item.2);
        s.resize(data_at + (s.len() - data_at).next_multiple_of(8), 0);
    }

    let (machine, relocation) = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => (0xAA64u16, 2u16),
        _ => (0x8664, 3),
    };
    let relocs_at = 60 + s.len();
    let symbols_at = relocs_at + items.len() * 10;
    let mut o = Vec::new();
    o.extend(machine.to_le_bytes());
    o.extend(1u16.to_le_bytes());
    put(&mut o, &[0, symbols_at as u32, 1, 0]);
    o.extend(b".rsrc\0\0\0");
    put(&mut o, &[0, 0, s.len() as u32, 60, relocs_at as u32, 0, items.len() as u32, 0x4040_0040]);
    o.extend(&s);
    for i in 0..items.len() {
        put(&mut o, &[(entries_at + i * 16) as u32, 0]);
        o.extend(relocation.to_le_bytes());
    }
    o.extend(b".rsrc\0\0\0");
    put(&mut o, &[0]);
    o.extend([1, 0, 0, 0, 3, 0]); // section 1, no type, static
    put(&mut o, &[4]); // no long names
    o
}
