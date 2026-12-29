//! Read primary-image extent metadata from an ISO Base Media File Format image.
//! Traverses only the relevant properties and never extracts encoded item data.

type BoxKind = [u8; 4];

pub(super) fn primary_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let meta = find_box(data, *b"meta")?.get(4..)?;
    let primary = find_box(meta, *b"pitm")?;
    let primary_id = match primary.first()? {
        0 => u32::from(u16_at(primary, 4)?),
        1 => u32_at(primary, 4)?,
        _ => return None,
    };
    let properties = find_box(meta, *b"iprp")?;
    let containers = find_box(properties, *b"ipco")?;
    boxes(properties)
        .filter(|(name, _)| name == b"ipma")
        .find_map(|(_, associations)| {
            let index = primary_extents(associations, primary_id, containers)?;
            let (_, extents) = boxes(containers).nth(index)?;
            let width = u32_at(extents, 4)?;
            let height = u32_at(extents, 8)?;
            (extents.first() == Some(&0) && width > 0 && height > 0).then_some((width, height))
        })
}

fn primary_extents(data: &[u8], primary_id: u32, containers: &[u8]) -> Option<usize> {
    let header = u32_at(data, 0)?;
    let version = header >> 24;
    if version > 1 {
        return None;
    }
    let wide_index = header & 1 != 0;
    let entry_count = u32_at(data, 4)?;
    let mut offset = 8;

    for _ in 0..entry_count {
        let (id, id_width) = if version == 0 {
            (u32::from(u16_at(data, offset)?), 2)
        } else {
            (u32_at(data, offset)?, 4)
        };
        offset += id_width;
        let count = usize::from(*data.get(offset)?);
        offset += 1;
        if id != primary_id {
            offset += if wide_index { count * 2 } else { count };
            continue;
        }
        for _ in 0..count {
            let index = if wide_index {
                let index = usize::from(u16_at(data, offset)? & 0x7fff);
                offset += 2;
                index
            } else {
                let index = usize::from(*data.get(offset)? & 0x7f);
                offset += 1;
                index
            };

            if let Some(index) = index.checked_sub(1) {
                if boxes(containers)
                    .nth(index)
                    .is_some_and(|(name, _)| &name == b"ispe")
                {
                    return Some(index);
                }
            }
        }
    }
    None
}

fn find_box(data: &[u8], expected: BoxKind) -> Option<&[u8]> {
    boxes(data).find_map(|(kind, body)| (kind == expected).then_some(body))
}

fn boxes(mut data: &[u8]) -> impl Iterator<Item = (BoxKind, &[u8])> {
    std::iter::from_fn(move || {
        let box_size = u32_at(data, 0)?;
        let kind = data.get(4..8)?.try_into().ok()?;
        let (header_size, size) = match box_size {
            0 => (8, data.len()),
            1 => (
                16,
                usize::try_from(u64::from_be_bytes(data.get(8..16)?.try_into().ok()?)).ok()?,
            ),
            size => (8, usize::try_from(size).ok()?),
        };
        let body = data.get(header_size..size)?;
        data = data.get(size..)?;
        Some((kind, body))
    })
}

fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        data.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        data.get(offset..offset + 4)?.try_into().ok()?,
    ))
}
