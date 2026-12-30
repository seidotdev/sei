//! Files that go with a message. What an image holds besides its picture, such as where it was
//! taken, goes no further than here.
use super::*;
use crate::interaction::invalid;
use data_encoding::BASE64;
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, RgbImage, codecs::jpeg::JpegEncoder,
    imageops::FilterType, metadata::Orientation,
};
use sei_store::{AttachmentStore, BlobStore};
use sei_types::{id::DeviceId, store::Attach};
use std::{collections::HashMap, io::Cursor, time::Instant};

/// One file as it is handed over.
pub(super) const WHOLE: usize = 20 << 20;
const TEXT: usize = 256 << 10;
/// Small enough that a message can have a few of them.
const PICTURE: usize = 600 << 10;
/// Vendors shrink or refuse what is larger.
const SIDE: u32 = 2000;
const OPEN: usize = 8;
const PATIENCE: Duration = Duration::from_secs(600);

/// A file that has not come in full.
struct Part {
    device: Option<DeviceId>,
    data: Vec<u8>,
    since: Instant,
}

#[derive(Default)]
pub(super) struct Parts(std::sync::Mutex<HashMap<String, Part>>);

/// What a request names to go with its message.
pub(super) fn asked(params: &Value) -> Result<Vec<Attach>, SeiError> {
    match &params["attach"] {
        Value::Null => Ok(Vec::new()),
        given => serde_json::from_value(given.clone())
            .map_err(|_| invalid("attach is a list of uploads, or of files of earlier messages")),
    }
}

/// What is here of a file after its next piece.
pub(super) enum Come {
    /// What to say to whoever sends it.
    More(Value),
    Whole(Vec<u8>),
}

/// Take in the next piece of a file, and the file once that was its last.
pub(super) async fn put(shared: &View, params: &Value) -> Result<Value, SeiError> {
    match gather(shared, params)? {
        Come::More(so_far) => Ok(so_far),
        Come::Whole(whole) => keep(shared, &name(params)?, whole).await,
    }
}

pub(super) fn gather(shared: &View, params: &Value) -> Result<Come, SeiError> {
    let device = match shared.caller {
        Caller::Local(_) => None,
        Caller::Device(id) => Some(id),
    };
    let piece = params["data"].as_str().unwrap_or_default();
    let piece = BASE64
        .decode(piece.as_bytes())
        .map_err(|_| invalid("data must be Base64"))?;
    let named = params["part"].as_str().map(str::to_owned);
    let mut parts = shared.parts.0.lock().unwrap();
    parts.retain(|_, part| part.since.elapsed() < PATIENCE);
    let id = match named {
        Some(id) if parts.get(&id).is_some_and(|part| part.device == device) => id,
        Some(_) => {
            return Err(invalid(
                "that file is not coming in any more; start it again",
            ));
        }
        None if parts.len() >= OPEN => {
            return Err(error(
                ErrorCode::Conflict,
                "too many files are coming in at once; try again soon",
            ));
        }
        None => uuid::Uuid::new_v4().to_string(),
    };
    let part = parts.entry(id.clone()).or_insert_with(|| Part {
        device,
        data: Vec::new(),
        since: Instant::now(),
    });
    if part.data.len() + piece.len() > WHOLE {
        parts.remove(&id);
        return Err(invalid("a file may have up to 20 MB"));
    }
    // A piece that is sent twice does not go in twice.
    match params["offset"].as_u64().unwrap_or_default() as usize {
        at if at == part.data.len() => part.data.extend(piece),
        at if part.data.get(at..) == Some(&piece[..]) => {}
        _ => return Err(invalid("the pieces of a file come in order")),
    }
    if params["last"] != true {
        return Ok(Come::More(
            json!({ "part": id, "received": part.data.len() }),
        ));
    }
    Ok(Come::Whole(parts.remove(&id).expect("just written").data))
}

pub(super) fn name(params: &Value) -> Result<String, SeiError> {
    let name: String = (params["name"].as_str().unwrap_or_default().chars())
        .filter(|c| !c.is_control() && !['"', '<', '>'].contains(c))
        .take(120)
        .collect();
    match name.trim().is_empty() {
        true => Err(invalid("name is required")),
        false => Ok(name),
    }
}

/// Keep a file that came in full, for a message of the same caller.
pub(super) async fn keep(shared: &View, name: &str, whole: Vec<u8>) -> Result<Value, SeiError> {
    let device = match shared.caller {
        Caller::Local(_) => None,
        Caller::Device(id) => Some(id),
    };
    let (data, media_type, redacted) = match image::guess_format(&whole) {
        Ok(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif) => {
            let seen = tokio::task::spawn_blocking(move || picture(&whole)).await;
            let (data, media_type) = (seen.map_err(|_| "its data is damaged".to_owned()))
                .and_then(|seen| seen)
                .map_err(|why| invalid(format!("{name} cannot be read as an image: {why}")))?;
            (data, media_type, false)
        }
        _ => {
            let text = String::from_utf8(whole)
                .ok()
                .filter(|text| !text.contains('\0') && !text.trim().is_empty());
            let Some(text) = text else {
                return Err(invalid(
                    "only text and images (PNG, JPEG, WebP, GIF) can go with a message; put \
                     another file into the project's folder and name it",
                ));
            };
            if text.len() > TEXT {
                return Err(invalid(
                    "a text may have up to 256 KB; put a longer one into the project's folder and \
                     name it",
                ));
            }
            let (_, redactor) = approved_env(shared, None, &Value::Null).await?;
            let clean = redactor.all(&text).text;
            let redacted = clean != text;
            (clean.into_bytes(), "text/plain", redacted)
        }
    };
    let blob = shared.store.put(&data).await?;
    let blob = data_encoding::HEXLOWER.encode(&blob);
    let bytes = data.len() as i64;
    let upload = (shared.store)
        .keep_upload(device, name, media_type, bytes, &blob)
        .await?;
    Ok(
        json!({ "upload": upload, "name": name, "media_type": media_type, "bytes": bytes,
        "redacted": redacted }),
    )
}

/// What was done in a panel, for a message to the agent that made it.
pub(super) async fn done(
    shared: &Shared,
    device: Option<DeviceId>,
    (name, kind): (&str, &str),
    what: &Value,
) -> Result<sei_types::id::UploadId, SeiError> {
    let data = what.to_string().into_bytes();
    let bytes = data.len() as i64;
    let blob = data_encoding::HEXLOWER.encode(&shared.store.put(&data).await?);
    let kept = shared.store.keep_upload(device, name, kind, bytes, &blob);
    kept.await
}

/// The picture alone, upright, and small enough for every vendor.
fn picture(data: &[u8]) -> Result<(Vec<u8>, &'static str), String> {
    let why = |e: image::ImageError| e.to_string();
    let mut reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let photo = reader.format() == Some(ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(20_000);
    limits.max_image_height = Some(20_000);
    limits.max_alloc = Some(400 << 20);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(why)?;
    let turned = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(why)?;
    image.apply_orientation(turned);
    let mut side = SIDE;
    loop {
        if image.width().max(image.height()) > side {
            image = image.resize(side, side, FilterType::Triangle);
        }
        // Without loss while that is small, which text on a screen gains from.
        if !photo {
            let mut out = Cursor::new(Vec::new());
            image.write_to(&mut out, ImageFormat::Png).map_err(why)?;
            if out.get_ref().len() <= PICTURE {
                return Ok((out.into_inner(), "image/png"));
            }
        }
        let mut out = Vec::new();
        (JpegEncoder::new_with_quality(&mut out, 85).encode_image(&on_white(&image)))
            .map_err(why)?;
        if out.len() <= PICTURE {
            return Ok((out, "image/jpeg"));
        }
        side = image.width().max(image.height()) * 3 / 4;
    }
}

/// JPEG knows nothing transparent, which would come out black.
fn on_white(image: &DynamicImage) -> RgbImage {
    let image = image.to_rgba8();
    RgbImage::from_fn(image.width(), image.height(), |x, y| {
        let [r, g, b, a] = image.get_pixel(x, y).0.map(u16::from);
        image::Rgb([r, g, b].map(|c| ((c * a + 255 * (255 - a)) / 255) as u8))
    })
}

/// The files of the message that `event` is, as its Worker takes them.
pub(super) async fn of(
    shared: &Shared,
    event: sei_types::id::EventId,
) -> Result<Vec<Value>, SeiError> {
    let mut files = Vec::new();
    for file in shared.store.attached(event).await? {
        let gone = || {
            error(
                ErrorCode::Conflict,
                &format!(
                    "the file {} that goes with it is not here any more",
                    file.name
                ),
            )
        };
        let blob = file.blob_sha256.as_deref().ok_or_else(gone)?;
        let blob = data_encoding::HEXLOWER.decode(blob.as_bytes()).ok();
        let blob: [u8; 32] = blob.and_then(|b| b.try_into().ok()).ok_or_else(gone)?;
        let data = shared.store.get(&blob).await?.ok_or_else(gone)?;
        let data = match file.media_type.as_str() {
            "text/plain" | sei_types::policy::IN_PANEL | sei_types::policy::SHOWN => {
                String::from_utf8_lossy(&data).into_owned()
            }
            _ => BASE64.encode(&data),
        };
        files.push(json!({ "name": file.name, "media_type": file.media_type, "data": data }));
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        // The left half is red.
        let half = RgbImage::from_fn(width, height, |x, _| match x < width / 2 {
            true => image::Rgb([255, 0, 0]),
            false => image::Rgb([0, 0, 255]),
        });
        JpegEncoder::new_with_quality(&mut out, 90)
            .encode_image(&half)
            .unwrap();
        out
    }

    #[test]
    fn a_picture_stands_upright_fits_and_says_nothing_else() {
        // Turned by a quarter, as a phone that is held upright writes it.
        let exif = b"\xff\xe1\x00\x22Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let mut taken = jpeg(3000, 1000);
        taken.splice(2..2, exif.iter().copied());
        let (seen, media_type) = picture(&taken).unwrap();
        assert_eq!(media_type, "image/jpeg");
        assert!(!seen.windows(4).any(|w| w == b"Exif"));
        let seen = image::load_from_memory(&seen).unwrap().to_rgb8();
        assert_eq!(seen.dimensions(), (667, 2000));
        assert!(seen.get_pixel(300, 100)[0] > 200, "red is on top");
        assert!(seen.get_pixel(300, 1900)[2] > 200);
    }

    #[test]
    fn what_is_transparent_becomes_white_and_noise_is_made_smaller() {
        let mut n = 7_u32;
        let noise = image::RgbaImage::from_fn(1500, 1500, |x, _| {
            n = n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgba([
                (n >> 8) as u8,
                (n >> 16) as u8,
                (n >> 24) as u8,
                if x < 100 { 0 } else { 255 },
            ])
        });
        let mut png = Cursor::new(Vec::new());
        noise.write_to(&mut png, ImageFormat::Png).unwrap();
        let (seen, media_type) = picture(png.get_ref()).unwrap();
        assert_eq!(media_type, "image/jpeg");
        assert!(seen.len() <= PICTURE);
        let seen = image::load_from_memory(&seen).unwrap().to_rgb8();
        assert!(seen.get_pixel(5, 5).0.iter().all(|c| *c > 230));
    }

    #[test]
    fn an_image_that_would_fill_the_memory_is_refused() {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_luma8(20_001, 1)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        assert!(picture(png.get_ref()).unwrap_err().contains("limit"));
        assert!(picture(b"\x89PNG\r\n\x1a\nrest").is_err());
    }
}
