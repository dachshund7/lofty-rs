use super::frame::list::FrameListBuilder;
use super::frame::read::ParsedFrame;
use super::header::Id3v2Header;
use super::tag::Id3v2Tag;
use crate::config::{ParseOptions, ParsingMode};
use crate::id3::v2::error::{FrameParseError, Id3v2ParseError};
use crate::id3::v2::util::synchsafe::UnsynchronizedStream;
use crate::id3::v2::{Frame, FrameId, FrameList, Id3v2TagFlags, Id3v2Version, TimestampFrame};

use std::borrow::Cow;
use std::cell::Cell;
use std::io::Read;

/// The deepest that frame lists can nest
///
/// Chapter (`CHAP`) and table of contents (`CTOC`) frames hold frames of their own, which are read
/// through [`read_all_frames_into_list`] again. Each level takes another stretch of the stack, so
/// a small tag of deeply nested chapters could otherwise overflow it, which aborts the process.
const MAX_FRAME_LIST_DEPTH: u8 = 16;

thread_local! {
	static FRAME_LIST_DEPTH: Cell<u8> = const { Cell::new(0) };
}

/// Counts a frame list being read on this thread, until it's dropped
struct FrameListDepth;

impl FrameListDepth {
	fn enter() -> Option<Self> {
		FRAME_LIST_DEPTH.with(|depth| {
			if depth.get() >= MAX_FRAME_LIST_DEPTH {
				return None;
			}

			depth.set(depth.get() + 1);
			Some(Self)
		})
	}
}

impl Drop for FrameListDepth {
	fn drop(&mut self) {
		FRAME_LIST_DEPTH.with(|depth| depth.set(depth.get() - 1));
	}
}

pub(crate) fn parse_id3v2<R>(
	bytes: &mut R,
	header: Id3v2Header,
	parse_options: ParseOptions,
) -> Result<Id3v2Tag, Id3v2ParseError>
where
	R: Read,
{
	log::debug!(
		"Parsing ID3v2 tag, size: {}, version: {:?}",
		header.size,
		header.version
	);

	let mut tag_bytes = bytes.take(u64::from(header.size - header.extended_size));

	// Prior to Id3v2.4, the tag-wide `unsynchronization` flag implied that unsynchronization was applied
	// to the *entire* content of the tag following the header, since there was no frame-level flag.
	// 2.4 added the `unsynchronization` flag to frame headers and made the tag-level flag equivalent to
	// setting flag on every frame.
	let mut ret;
	if header.flags.unsynchronisation && header.version < Id3v2Version::V4 {
		// Unsynchronize the entire tag
		let mut unsynchronized_reader = UnsynchronizedStream::new(tag_bytes);
		ret = read_all_frames_into_tag(&mut unsynchronized_reader, header, parse_options)?;

		// Get the `Take` back from the `UnsynchronizedStream`
		tag_bytes = unsynchronized_reader.into_inner();
	} else {
		ret = read_all_frames_into_tag(&mut tag_bytes, header, parse_options)?;
	}

	// Throw away the rest of the tag (padding, bad frames)
	std::io::copy(&mut tag_bytes, &mut std::io::sink())?;

	// Construct TDRC frame from TYER, TDAT, and TIME frames
	if parse_options.implicit_conversions && header.version == Id3v2Version::V3 {
		construct_tdrc_from_v3(&mut ret, parse_options.parsing_mode)?;
	}

	Ok(ret)
}

fn construct_tdrc_from_v3(
	tag: &mut Id3v2Tag,
	parse_mode: ParsingMode,
) -> Result<(), FrameParseError> {
	const TYER: FrameId<'_> = FrameId::Valid(Cow::Borrowed("TYER"));
	const TDRC: FrameId<'_> = FrameId::Valid(Cow::Borrowed("TDRC"));
	const TDAT: FrameId<'_> = FrameId::Valid(Cow::Borrowed("TDAT"));
	const TIME: FrameId<'_> = FrameId::Valid(Cow::Borrowed("TIME"));

	// Our TYER frame gets converted to TDRC earlier
	let Some(year_frame) = tag.remove(&TDRC).next() else {
		return Ok(());
	};

	let Frame::Timestamp(year_frame) = year_frame else {
		log::warn!("TYER frame is not a timestamp frame, retaining.");
		tag.insert(year_frame);
		return Ok(());
	};

	if year_frame.timestamp.month.is_some() {
		// This is not a spec-compliant TYER frame
		//
		// Some encoders write a full date in the TYER frame: <https://github.com/Serial-ATA/lofty-rs/issues/794>
		//
		// Even in that case, we'll still allow the `TDAT` and `TIME` frames to overwrite the timestamp.
		if parse_mode == ParsingMode::Strict {
			return Err(FrameParseError::message(
				Some(TYER),
				"invalid year frame, likely contains a full timestamp",
			));
		}

		log::warn!("invalid `TYER` frame, the date may not be correct");
	}

	let mut tdrc = year_frame.timestamp;

	let mut date_used = false;
	let mut time_used = false;
	'build: {
		let Some(date) = tag.get_text(&TDAT) else {
			break 'build;
		};

		if date.len() != 4 || !date.chars().all(|c| c.is_ascii_digit()) {
			log::warn!("Invalid TDAT frame, retaining.");
			break 'build;
		}

		let (Ok(day), Ok(month)) = (date[..2].parse::<u8>(), date[2..].parse::<u8>()) else {
			log::warn!("Invalid TDAT frame, retaining.");
			break 'build;
		};

		tdrc.month = Some(month);
		tdrc.day = Some(day);
		date_used = true;

		let Some(time) = tag.get_text(&TIME) else {
			break 'build;
		};

		if time.len() != 4 || !time.chars().all(|c| c.is_ascii_digit()) {
			log::warn!("Invalid TIME frame, retaining.");
			break 'build;
		}

		let (Ok(hour), Ok(minute)) = (time[..2].parse::<u8>(), time[2..].parse::<u8>()) else {
			log::warn!("Invalid TIME frame, retaining.");
			break 'build;
		};

		tdrc.hour = Some(hour);
		tdrc.minute = Some(minute);
		time_used = true;
	}

	tag.insert(Frame::Timestamp(TimestampFrame::new(
		FrameId::Valid(Cow::Borrowed("TDRC")),
		year_frame.encoding,
		tdrc,
	)));

	if date_used {
		let _ = tag.remove(&TDAT);
	}

	if time_used {
		let _ = tag.remove(&TIME);
	}

	Ok(())
}

/// The ID3v2 tags of a file that has more than one, merged into the first
///
/// Duplicate tags have their frames appended to the first, as
/// [`FrameList::insert`] would (<https://github.com/Serial-ATA/lofty-rs/issues/87>).
/// Inserting them into the tag one at a time would take time quadratic in
/// their number, so they go through one indexed builder for all the tags.
#[derive(Default)]
pub(crate) struct MergedTags {
	first: Option<Id3v2Tag>,
	frames: Option<FrameListBuilder<'static>>,
}

impl MergedTags {
	pub(crate) fn add(&mut self, tag: Id3v2Tag) {
		let Some(first) = self.first.as_mut() else {
			self.first = Some(tag);
			return;
		};
		let frames = self.frames.get_or_insert_with(|| {
			log::warn!("Duplicate ID3v2 tag found, appending frames to previous tag");
			FrameListBuilder::from_list(std::mem::take(&mut first.frames))
		});
		for frame in tag.frames {
			drop(frames.insert(frame));
		}
	}

	/// Whether a tag has been added
	pub(crate) fn has_first(&self) -> bool {
		self.first.is_some()
	}

	pub(crate) fn finish(self) -> Option<Id3v2Tag> {
		let mut tag = self.first?;
		if let Some(frames) = self.frames {
			tag.frames = frames.build();
		}
		Some(tag)
	}
}

pub(super) fn read_all_frames_into_tag<R>(
	reader: &mut R,
	header: Id3v2Header,
	parse_options: ParseOptions,
) -> Result<Id3v2Tag, FrameParseError>
where
	R: Read,
{
	let mut tag = Id3v2Tag::default();
	tag.original_version = header.version;
	tag.set_flags(header.flags);
	tag.frames = read_all_frames_into_list(reader, header.version, header.flags, parse_options)?;

	Ok(tag)
}

pub(super) fn read_all_frames_into_list(
	reader: &mut dyn Read,
	version: Id3v2Version,
	flags: Id3v2TagFlags,
	parse_options: ParseOptions,
) -> Result<FrameList<'static>, FrameParseError> {
	let Some(_depth) = FrameListDepth::enter() else {
		return Err(FrameParseError::message(
			None,
			format!("frames are nested more than {MAX_FRAME_LIST_DEPTH} levels deep"),
		));
	};

	// Built with an index, as a crafted tag can hold many distinct frames
	let mut list = FrameListBuilder::new();

	loop {
		match ParsedFrame::read(reader, version, flags, parse_options)? {
			ParsedFrame::Next(frame) => {
				let frame_value_is_empty = frame.is_empty();
				if let Some(replaced_frame) = list.insert(frame) {
					// Duplicate frames are not allowed. But if this occurs we try
					// to keep the frame with the non-empty content. Superfluous,
					// duplicate frames that follow the first frame are often empty.
					if frame_value_is_empty == Some(true)
						&& replaced_frame.is_empty() == Some(false)
					{
						log::warn!(
							"Restoring non-empty frame with ID \"{id}\" that has been replaced by \
							 an empty frame with the same ID",
							id = replaced_frame.id()
						);
						drop(list.insert(replaced_frame));
					} else {
						log::warn!(
							"Replaced frame with ID \"{id}\" by a frame with the same ID",
							id = replaced_frame.id()
						);
					}
				}
			},
			// No frame content found or ignored due to errors, but we can expect more frames
			ParsedFrame::Skip => {},
			// No frame content found, and we can expect there are no more frames
			ParsedFrame::Eof => break,
		}
	}

	Ok(list.build())
}

#[cfg(test)]
mod tests {
	use super::parse_id3v2;
	use crate::config::ParseOptions;
	use crate::tag::items::Timestamp;

	#[test_log::test]
	fn zero_size_id3v2() {
		use crate::config::ParsingMode;
		use crate::id3::v2::header::Id3v2Header;

		use std::io::Cursor;

		let parse_options = ParseOptions::new().parsing_mode(ParsingMode::Strict);
		let mut f = Cursor::new(std::fs::read("tests/tags/assets/id3v2/zero.id3v2").unwrap());
		let header = Id3v2Header::parse(&mut f, parse_options).unwrap();
		assert!(parse_id3v2(&mut f, header, parse_options).is_ok());
	}

	#[test_log::test]
	fn bad_frame_id_relaxed_id3v2() {
		use crate::config::ParsingMode;
		use crate::id3::v2::header::Id3v2Header;
		use crate::prelude::*;

		use std::io::Cursor;

		// Contains a frame with a "+" in the ID, which is invalid.
		// All other frames in the tag are valid, however.
		let parse_options = ParseOptions::new().parsing_mode(ParsingMode::Relaxed);
		let mut f = Cursor::new(
			std::fs::read("tests/tags/assets/id3v2/bad_frame_otherwise_valid.id3v24").unwrap(),
		);
		let header = Id3v2Header::parse(&mut f, parse_options).unwrap();
		let id3v2 = parse_id3v2(&mut f, header, parse_options);
		assert!(id3v2.is_ok());

		let id3v2 = id3v2.unwrap();

		// There are 6 valid frames and 1 invalid frame
		assert_eq!(id3v2.len(), 6);

		assert_eq!(id3v2.title().as_deref(), Some("Foo title"));
		assert_eq!(id3v2.artist().as_deref(), Some("Bar artist"));
		assert_eq!(id3v2.comment().as_deref(), Some("Qux comment"));
		assert_eq!(
			id3v2.date(),
			Some(Timestamp {
				year: 1984,
				..Default::default()
			})
		);
		assert_eq!(id3v2.track(), Some(1));
		assert_eq!(id3v2.genre().as_deref(), Some("Classical"));
	}

	/// An ID3v2.4 tag holding a chapter, which holds a chapter, and so on, `levels` deep
	fn nested_chapters(levels: usize) -> Vec<u8> {
		fn synchsafe(size: usize) -> [u8; 4] {
			let size = u32::try_from(size).unwrap();
			[size >> 21, size >> 14, size >> 7, size].map(|byte| (byte & 0x7F) as u8)
		}

		let mut frames = Vec::new();
		for _ in 0..levels {
			// The element ID, then the start and end times and offsets, then the frames inside
			let mut content = b"chp\0".to_vec();
			content.extend([0; 16]);
			content.append(&mut frames);

			frames = b"CHAP".to_vec();
			frames.extend(synchsafe(content.len()));
			frames.extend([0, 0]);
			frames.extend(content);
		}

		let mut tag = b"ID3\x04\x00\x00".to_vec();
		tag.extend(synchsafe(frames.len()));
		tag.extend(frames);
		tag
	}

	#[test_log::test]
	fn deeply_nested_chapters() {
		use crate::config::ParsingMode;
		use crate::id3::v2::header::Id3v2Header;

		use std::io::Cursor;

		let parse = |levels, parsing_mode| {
			let options = ParseOptions::new().parsing_mode(parsing_mode);
			let mut reader = Cursor::new(nested_chapters(levels));
			let header = Id3v2Header::parse(&mut reader, options).unwrap();
			parse_id3v2(&mut reader, header, options)
		};

		// The tag's own frames are the first level, so the deepest chapter's frames are one more
		let max_chapters = usize::from(super::MAX_FRAME_LIST_DEPTH) - 1;
		assert!(parse(max_chapters, ParsingMode::Strict).is_ok());
		assert!(parse(max_chapters + 1, ParsingMode::Strict).is_err());

		// Deep enough to overflow the stack without the limit
		for parsing_mode in [
			ParsingMode::Strict,
			ParsingMode::BestAttempt,
			ParsingMode::Relaxed,
		] {
			assert!(parse(1000, parsing_mode).is_err());
		}

		// The levels of a failed read are no longer counted
		assert!(parse(max_chapters, ParsingMode::Strict).is_ok());
	}

	/// An ID3v2.4 tag of `count` TXXX frames, each with a description of its own
	fn distinct_user_texts(count: usize) -> Vec<u8> {
		fn synchsafe(size: usize) -> [u8; 4] {
			let size = u32::try_from(size).unwrap();
			[size >> 21, size >> 14, size >> 7, size].map(|byte| (byte & 0x7F) as u8)
		}

		let mut frames = Vec::new();
		for n in 0..count {
			// Latin-1, the description, then the value
			let content = format!("\0d{n}\0v");
			frames.extend(b"TXXX");
			frames.extend(synchsafe(content.len()));
			frames.extend([0, 0]);
			frames.extend(content.bytes());
		}

		let mut tag = b"ID3\x04\x00\x00".to_vec();
		tag.extend(synchsafe(frames.len()));
		tag.extend(frames);
		tag
	}

	// Each frame read was compared with all the frames before it, so that a
	// tag of a few megabytes of distinct frames took minutes to read
	#[test_log::test]
	fn many_distinct_frames_read_in_linear_time() {
		use crate::id3::v2::header::Id3v2Header;

		use std::io::Cursor;
		use std::time::{Duration, Instant};

		const COUNT: usize = 100_000;

		let options = ParseOptions::new();
		let mut reader = Cursor::new(distinct_user_texts(COUNT));
		let start = Instant::now();
		let header = Id3v2Header::parse(&mut reader, options).unwrap();
		let tag = parse_id3v2(&mut reader, header, options).unwrap();
		assert_eq!(tag.len(), COUNT);
		// Well under a second, where comparing each frame with the others
		// takes minutes
		assert!(
			start.elapsed() < Duration::from_secs(20),
			"{:?}",
			start.elapsed()
		);
	}

	#[test_log::test]
	fn merged_tags_insert_the_later_frames_into_the_first_tag() {
		use super::MergedTags;
		use crate::id3::v2::Id3v2Tag;
		use crate::prelude::*;

		use std::time::{Duration, Instant};

		let tag = |title: &str, user_text: Option<(&str, &str)>| {
			let mut tag = Id3v2Tag::new();
			tag.set_title(title.to_string());
			if let Some((description, content)) = user_text {
				let _ = tag.insert_user_text(description.to_string(), content.to_string());
			}
			tag
		};

		assert!(MergedTags::default().finish().is_none());

		let mut merged = MergedTags::default();
		merged.add(tag("First", Some(("a", "1"))));
		assert!(merged.has_first());
		merged.add(tag("Second", Some(("b", "2"))));
		merged.add(tag("Third", Some(("a", "3"))));
		let merged = merged.finish().unwrap();
		assert_eq!(merged.title().as_deref(), Some("Third"));
		assert_eq!(merged.get_user_text("a"), Some("3"));
		assert_eq!(merged.get_user_text("b"), Some("2"));
		assert_eq!(merged.len(), 3);

		// A file of many tags, each of a frame of its own
		const COUNT: usize = 100_000;
		let start = Instant::now();
		let mut merged = MergedTags::default();
		for n in 0..COUNT {
			let mut tag = Id3v2Tag::new();
			let _ = tag.insert_user_text(format!("d{n}"), String::from("v"));
			merged.add(tag);
		}
		assert_eq!(merged.finish().unwrap().len(), COUNT);
		assert!(
			start.elapsed() < Duration::from_secs(20),
			"{:?}",
			start.elapsed()
		);
	}
}
