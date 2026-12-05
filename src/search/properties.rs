use super::{Compiler, FULL_PATH, Mode, values};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::types::ValueRef;
use std::{os::windows::ffi::OsStrExt, path::Path};
use windows::{
    Win32::{
        Foundation::{PROPERTYKEY, RPC_E_CHANGED_MODE},
        System::{
            Com::{
                COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
                StructuredStorage::{
                    PROPVARIANT, PropVariantClear, PropVariantGetElementCount,
                    PropVariantGetStringElem, PropVariantToDouble, PropVariantToFileTime,
                    PropVariantToInt64, PropVariantToStringAlloc,
                },
            },
            Variant::{PSTF_UTC, VT_EMPTY, VT_NULL, VT_VECTOR},
        },
        UI::Shell::PropertiesSystem::{
            GPS_DEFAULT, IPropertyDescription, IPropertyStore, PSGetPropertyDescriptionByName,
            SHGetPropertyStoreFromParsingName,
        },
    },
    core::{Interface, PCWSTR, PWSTR},
};

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Integer,
    Decimal(f64),
    Duration,
    Size,
    Date,
}

#[derive(Clone, Copy)]
struct Property {
    key: PROPERTYKEY,
    kind: Kind,
}

struct Apartment(bool);

impl Apartment {
    fn enter() -> Option<Self> {
        let status = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        (status.is_ok() || status == RPC_E_CHANGED_MODE).then_some(Self(status.is_ok()))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct PropertyValue(PROPVARIANT);

impl Drop for PropertyValue {
    fn drop(&mut self) {
        let _ = unsafe { PropVariantClear(&mut self.0) };
    }
}

impl Property {
    fn resolve(name: &str, kind: Option<Kind>) -> Result<Self> {
        let _com = Apartment::enter().context("Could not initialize Windows properties")?;
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let mut out = std::ptr::null_mut();
        let mut key = PROPERTYKEY::default();
        let description = unsafe {
            PSGetPropertyDescriptionByName(
                PCWSTR(wide.as_ptr()),
                &IPropertyDescription::IID,
                &mut out,
            )
            .with_context(|| format!("Unknown Windows property: {name}"))?;
            IPropertyDescription::from_raw(out)
        };
        unsafe { description.GetPropertyKey(&mut key)? };
        let kind = kind.unwrap_or(match unsafe { description.GetPropertyType()? } {
            2 | 3 | 11 | 16..=23 => Kind::Integer,
            4 | 5 | 6 | 14 => Kind::Decimal(1.0),
            64 => Kind::Date,
            _ => Kind::Text,
        });
        Ok(Self { key, kind })
    }

    fn read<T>(self, path: &Path, read: impl FnOnce(&PROPVARIANT, u16) -> Option<T>) -> Option<T> {
        let _com = Apartment::enter()?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let store: IPropertyStore =
            unsafe { SHGetPropertyStoreFromParsingName(PCWSTR(wide.as_ptr()), None, GPS_DEFAULT) }
                .ok()?;
        let value = PropertyValue(unsafe { store.GetValue(&self.key) }.ok()?);
        let vt = unsafe { value.0.Anonymous.Anonymous.vt.0 };
        if vt == VT_EMPTY.0 || vt == VT_NULL.0 {
            return None;
        }
        read(&value.0, vt)
    }

    fn number(self, path: &Path) -> Option<i64> {
        self.read(path, |value, _| match self.kind {
            Kind::Duration => unsafe { PropVariantToInt64(value) }
                .ok()
                .map(|ticks| ticks / 10),
            Kind::Date => {
                let time = unsafe { PropVariantToFileTime(value, PSTF_UTC) }.ok()?;
                let ticks = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
                (ticks != 0).then(|| (ticks / 10_000_000) as i64 - 11_644_473_600)
            }
            Kind::Decimal(scale) => {
                values::to_millionths(unsafe { PropVariantToDouble(value) }.ok()? / scale)
            }
            _ => unsafe { PropVariantToInt64(value) }.ok(),
        })
    }

    fn any_text(self, path: &Path, test: impl Fn(&str) -> bool) -> Option<bool> {
        self.read(path, |value, vt| {
            if vt & VT_VECTOR.0 == 0 {
                return copy_string(unsafe { PropVariantToStringAlloc(value) }.ok()?)
                    .map(|text| test(&text));
            }
            let length = unsafe { PropVariantGetElementCount(value) };
            Some((0..length).any(|i| {
                unsafe { PropVariantGetStringElem(value, i) }
                    .ok()
                    .and_then(copy_string)
                    .is_some_and(|text| test(&text))
            }))
        })
    }
}

fn copy_string(value: PWSTR) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let text = unsafe { value.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(value.0.cast())) };
    text
}

impl Compiler<'_> {
    fn property_number(&mut self, property: Property) -> Result<String> {
        let access = self.access.clone();
        self.path_number(move |path| {
            access
                .can_read_properties(path)
                .then(|| property.number(path))
                .flatten()
        })
    }

    pub(super) fn property_term(&mut self, key: &str, value: &str, mode: Mode) -> Result<String> {
        if matches!(key, "dimension" | "dimensions" | "orientation") {
            return self.image_dimensions(key, value);
        }
        let (name, kind, value) = if key == "property" {
            let (name, value) = value
                .split_once(':')
                .context("Expected property:System.Property:value")?;
            (name, None, value)
        } else {
            let (name, kind) =
                alias(key).with_context(|| format!("Unsupported search function: {key}:"))?;
            (name, kind, value)
        };
        let property = Property::resolve(name, kind)?;
        let statement = match property.kind {
            Kind::Text => {
                let unknown = value.eq_ignore_ascii_case("unknown");
                let non_empty = value.is_empty();
                let patterns = value
                    .split(';')
                    .map(|part| mode.pattern(part, false))
                    .collect::<Result<Vec<_>>>()?;
                self.path = true;
                let access = self.access.clone();
                let function = self.text_function(move |input| {
                    if matches!(input, ValueRef::Null) {
                        return Ok(unknown);
                    }
                    let path = Path::new(input.as_str()?);
                    if !access.can_read_properties(path) {
                        return Ok(unknown);
                    }
                    let matched = property.any_text(path, |text| {
                        if unknown {
                            return false;
                        }
                        if non_empty {
                            return !text.is_empty();
                        }
                        let normalized;
                        let text = if mode.normalizes() {
                            normalized = mode.normalize(text);
                            &normalized
                        } else {
                            text
                        };
                        patterns.iter().any(|pattern| pattern.is_match(text))
                    });
                    Ok(matched.unwrap_or(unknown))
                })?;
                format!("{function}({FULL_PATH})")
            }
            kind => {
                let test = match kind {
                    Kind::Integer => values::numbers(value),
                    Kind::Decimal(_) => values::decimals(value),
                    Kind::Duration => values::durations(value),
                    Kind::Date => values::dates(value),
                    Kind::Size => values::sizes(value),
                    Kind::Text => unreachable!(),
                }?;
                let function = self.property_number(property)?;
                self.numeric(&format!("{function}({FULL_PATH})"), test)
            }
        };
        Ok(statement)
    }

    fn image_dimensions(&mut self, key: &str, value: &str) -> Result<String> {
        let width = Property::resolve("System.Image.HorizontalSize", Some(Kind::Integer))?;
        let height = Property::resolve("System.Image.VerticalSize", Some(Kind::Integer))?;
        if key == "orientation" {
            let operator = match value.to_ascii_lowercase().as_str() {
                "landscape" => ">",
                "portrait" => "<",
                "square" => "=",
                _ => bail!("Expected landscape, portrait, or square"),
            };
            let w = self.property_number(width)?;
            let h = self.property_number(height)?;
            return Ok(format!("{w}({FULL_PATH}){operator}{h}({FULL_PATH})"));
        }
        let value = value.to_ascii_lowercase();
        let pair = |text: &str| -> Result<(u32, u32)> {
            let (w, h) = text
                .split_once('x')
                .context("Expected dimensions in WIDTHxHEIGHT format")?;
            Ok((w.parse()?, h.parse()?))
        };
        let (from, to) = if let Some((from, to)) = value.split_once("..") {
            (pair(from)?, pair(to)?)
        } else {
            let pair = pair(&value)?;
            (pair, pair)
        };
        ensure!(
            from.0 <= to.0 && from.1 <= to.1,
            "Reversed dimensions range"
        );
        let w = self.property_number(width)?;
        let h = self.property_number(height)?;
        Ok(format!(
            "({w}({FULL_PATH}) BETWEEN {} AND {} AND {h}({FULL_PATH}) BETWEEN {} AND {})",
            from.0, to.0, from.1, to.1
        ))
    }
}

fn alias(key: &str) -> Option<(&'static str, Option<Kind>)> {
    let name = match key {
        "album" | "albumtitle" => "System.Music.AlbumTitle",
        "albumartist" => "System.Music.AlbumArtist",
        "artist" => "System.Music.Artist",
        "author" | "authors" => "System.Author",
        "bitdepth" => "System.Image.BitDepth",
        "bitrate" | "audiobitrate" => {
            return Some(("System.Audio.EncodingBitrate", Some(Kind::Decimal(1000.0))));
        }
        "videobitrate" => {
            return Some(("System.Video.EncodingBitrate", Some(Kind::Decimal(1000.0))));
        }
        "totalbitrate" => return Some(("System.Video.TotalBitrate", Some(Kind::Decimal(1000.0)))),
        "framerate" => return Some(("System.Video.FrameRate", Some(Kind::Decimal(1000.0)))),
        "audiochannels" | "audiochannelcount" => "System.Audio.ChannelCount",
        "audiosamplerate" | "samplerate" => "System.Audio.SampleRate",
        "audiosamplesize" => "System.Audio.SampleSize",
        "audiocompression" => "System.Audio.Compression",
        "audioformat" => "System.Audio.Format",
        "cameramake" => "System.Photo.CameraManufacturer",
        "cameramodel" => "System.Photo.CameraModel",
        "colorprofile" | "colorspace" => "System.Photo.ColorSpace",
        "comment" | "comments" => "System.Comment",
        "company" => "System.Company",
        "composer" => "System.Music.Composer",
        "conductor" => "System.Music.Conductor",
        "contenttype" | "mimetype" => "System.ContentType",
        "copyright" => "System.Copyright",
        "dateencoded" | "datemediacreated" => "System.Media.DateEncoded",
        "datetaken" => "System.Photo.DateTaken",
        "dateacquired" => "System.DateAcquired",
        "datecontentcreated" => "System.Document.DateCreated",
        "datelastsaved" => "System.Document.DateSaved",
        "dateprinted" | "datelastprinted" => "System.Document.DatePrinted",
        "description" => "System.FileDescription",
        "director" => "System.Video.Director",
        "exposuretime" => "System.Photo.ExposureTime",
        "exposurebias" => "System.Photo.ExposureBias",
        "exposureprogram" => "System.Photo.ExposureProgram",
        "fnumber" => "System.Photo.FNumber",
        "focallength" => "System.Photo.FocalLength",
        "genre" => "System.Music.Genre",
        "height" => "System.Image.VerticalSize",
        "width" => "System.Image.HorizontalSize",
        "frameheight" | "videoheight" => "System.Video.FrameHeight",
        "framewidth" | "videowidth" => "System.Video.FrameWidth",
        "horizontalresolution" => "System.Image.HorizontalResolution",
        "verticalresolution" => "System.Image.VerticalResolution",
        "isospeed" => "System.Photo.ISOSpeed",
        "kind" | "perceivedtype" => "System.Kind",
        "lastauthor" => "System.Document.LastAuthor",
        "lensmodel" => "System.Photo.LensModel",
        "linecount" => "System.Document.LineCount",
        "wordcount" => "System.Document.WordCount",
        "pagecount" => "System.Document.PageCount",
        "productname" => "System.Software.ProductName",
        "productversion" | "version" | "fileversion" => "System.FileVersion",
        "publisher" => "System.Music.Publisher",
        "rating" => "System.Rating",
        "subtitle" => "System.Media.SubTitle",
        "subject" => "System.Subject",
        "tag" | "tags" | "keywords" => "System.Keywords",
        "title" => "System.Title",
        "track" | "tracknumber" => "System.Music.TrackNumber",
        "type" => "System.ItemTypeText",
        "shortcuttarget" => "System.Link.TargetParsingPath",
        "year" => "System.Media.Year",
        "sizeondisk" | "allocationsize" => {
            return Some(("System.FileAllocationSize", Some(Kind::Size)));
        }
        "length" | "duration" => return Some(("System.Media.Duration", Some(Kind::Duration))),
        "totaleditingtime" => {
            return Some(("System.Document.TotalEditingTime", Some(Kind::Duration)));
        }
        _ => return None,
    };
    Some((name, None))
}
