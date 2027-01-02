# Changelog

## Unreleased

### All builds

- JPEGs that give their height a second time, after the image data, are
  recompressed. Some software writes these. They were left as they are.
- Uncompressed images with a line end counted as part of their data are
  recompressed. They were left as they are.
- Uncompressed images are no longer turned into JPEGs that are larger than what
  lossless compression makes of them, and RGB images of a few pixels no longer
  get a palette that is larger than what it saves.

## 0.11.0

### All builds

- JPEGs with a `/ColorTransform` of 1 are recompressed if that only says what
  is so without it, and so are those with a `/Quality`, which means nothing to
  viewers. Some software writes these. They were left as they are.
- Images with a TIFF predictor, or with a PNG predictor whose parameters divide
  the rows in another way than the image does, are recompressed. They were left
  as they are.
- PNG predictors with pixels of 12 bits are undone as viewers do it. Images
  were not affected.
- Documents with more than 512 bytes of text after their end are read. Some
  servers append a web page to the files they send. They were refused, and still
  are if there is anything but text, or words that an update of the document
  would have.

## 0.10.0

### All builds

- Recompressed gray and RGB images take less space: about 9% less at equal
  quality in images from real documents. At the same quality number most look
  the same as before; images with sharp colored edges lose a little quality
  and shrink by about 18%. Pale or low-contrast text and fine paper texture
  also lose a little and shrink by 27 to 40%; raise the number if that matters.
- Pale colors on a part of a scanned page, such as light green, cream or pink
  boxes and table rows, are kept. The page became gray if nothing else on it
  was colored.
- More small files made to keep pdfdiet busy for minutes are done within
  seconds. Where images share one very large mask, only the first of them are
  recompressed; the others are packed without a loss.
- Documents where more than 16 references lead to each other in a row are
  refused with "too much work reading references". None of 2,650 test
  documents has that many.
- The log says so if a document claims to conform to PDF/A: the result does not
  conform to PDF/A-1, and is not checked for the other parts.
- The npm package and the macOS build write the same bytes for all 2,650 test
  documents (smallpeg 0.21). One CMYK image came out slightly different.
- Documents with large photos or scans take less memory (smallpeg 0.22): with
  a 12-megapixel photo about 20% less, and 25 to 35% less in the npm package.
  The results and the time are the same.
- At low quality settings, white paper in recompressed images stays white.
  Smooth CMYK images take more space: by 6 to 7% at quality 80 in two test
  documents, and by up to 19% at 50.

## 0.9.3

### All builds

- JPEGs coded in RGB whose components are named by letters, such as R, G and
  B, are packed better without a loss. They were left as they are.
- JPEGs whose scans list the components in another order than the header are
  left as they are. Recompressing them changed their colors on macOS.
- Long tagged documents full of tables are no longer refused with "too much
  work reading objects" that early: one with 240 cells on each page may have
  over 1,200 pages instead of 650. They also take a little less memory.
- Updated documents with more or less space than usual around the offset after
  `startxref` are read. So are those where an offset leads to the space before
  a cross-reference table.
- Documents with a field for a signature where nobody has signed yet are no
  longer refused as digitally signed.
- Type 1 fonts with a glyph that has more stem hints in one direction than a
  CFF glyph can state at once (24) are not converted to CFF. Some viewers, such
  as pdf.js, left out such a glyph.
- Type 1 fonts as macOS writes them for fonts such as PingFang are converted to
  CFF. Documents with many of them get about 10% smaller.
- Large Flate images take less memory, above all on macOS: a file made to have
  80 images with one large mask took 6.8 GB and takes 0.7 GB.
- Small files made to take minutes, whose many pages share a long list of
  annotations or are below a long chain of page tree nodes, take seconds.
- Numbers keep up to ten decimals. Those with more than about seven digits
  were rounded, which moved the coordinates of maps (GeoPDF) by up to half a
  meter.
- Recompressed images of documents and screenshots are a little smaller, and
  so are CMYK images (smallpeg 0.20). Photos stay about the same.

### Command-line tools

- An output file can have a name as long as the file system allows. Names
  close to that length failed with "File name too long".
- `pdfdiet inspect in.pdf | head -1` and the like no longer end in an error
  when the reader closes the pipe.

### npm

- Images made smaller come out the same as from the Rust command-line tool.
  A few samples used to differ slightly. In rare cases the encoder still
  rounds differently.

## 0.9.2

### All builds

- An updated document whose last `%%EOF` is missing or cut off is read in its
  newest revision. Before, a short update was lost without a word: the output
  had the content of the revision before. If more of the update is gone, the
  document is refused.
- Merging the subsets of a TrueType font no longer turns spaces into letters.
  This happened where the program that wrote the PDF numbers the glyphs of
  each subset anew, and one subset has a space where another has a letter:
  "Fig 1" could become "Fig-1". Subsets are now merged only if the text of the
  document is known not to reach such glyphs.
- Images of one color that have their shape in a soft mask (signatures, logos)
  no longer get jagged edges: a mask is not made smaller than its image any
  more. Images of one color are made smaller together with their mask.
- Images cut out by a 1-bit or inverted mask, and CMYK images, no longer get a
  dark fringe from the hidden colors around them. If a mask is of a kind that
  is not read (JPEG 2000, JBIG2, CCITT), its image is only packed better.
- Thin lines of a mask that is finer than its image keep their colors.

## 0.9.1

### All builds

- Encrypted documents with a stream that has a filter of its own for this
  (`/Crypt`) and its parameters in the short form `/DP` are decrypted right.
  Before, the content of that stream, or the parameters of its other filters,
  could come out wrong. Such a stream is also shown again by viewers that do
  not know this filter if its filters or parameters are written elsewhere in
  the document.
- JPEGs that are only packed better, without a loss, keep the numbers of their
  color components. Some RGB images were shown in other colors on macOS
  afterwards.
- JPEGs whose Adobe segment is cut off, contradicts another one, comes after
  the first scan, or has a value that is not defined for CMYK are no longer
  recompressed, which changed their colors in some viewers. JPEGs with stray
  bytes in their header are left as they are.
- An entry `/DP` or `/F` left over from the cross-reference stream or trailer
  of the file read no longer makes the document unreadable for viewers that go
  by it.
- Very large JPEGs take up to 7% less time, with the same output. Reducing
  their resolution also takes less memory (smallpeg 0.19).

## 0.9.0

### All builds

- **JPEG images are read by smallpeg now.** Images that are recompressed come
  out very slightly different; on average they are as close to the original as
  before.
- JPEGs whose chroma has a higher resolution than their luma, which are rare,
  no longer come out garbled.
- JPEGs whose colors viewers do not agree on (a header that says RGB in one
  place and YCbCr in another, for example) are no longer recompressed, which
  changed their colors in some viewers.
- JPEGs that are damaged or cut off are left as they are. Before, the damage
  could look different afterwards. Those that lack only the marker at their
  end are still recompressed.
- **`--strip-jpeg-metadata` could leave metadata in place without a word.** It
  passed over JPEGs that come with parameters such as `/ColorTransform`, that
  are compressed more than once, or that take less room compressed together
  with their metadata, and soft masks that do not say that they are images. It
  removes it from these too now. The log says so if there are JPEGs that may
  still have some, because they are damaged, very large or stored in an
  unusual way. As before, images written into the content of a page are not
  looked at; the help says so now.
- `--strip-jpeg-metadata` no longer removes parts of the image, or all of it,
  from a damaged JPEG in which something looks like its end or like metadata.
  It only changes JPEGs that it can read in full and whose picture stays the
  same.
- Images with filter parameters that cannot be made sense of, in the short form
  `/DP`, are no longer recompressed, which could change their colors.
- Subsetting a TrueType font whose data has a predictor, which is rare, no
  longer makes the font unreadable.
- Content that is not compressed but has parameters for a filter no longer
  becomes unreadable if these are unusual.
- The WebAssembly module is about 15% smaller. Very large JPEGs take about 10
  to 15% more time; memory is about the same or less.

### Rust crate

- The library needs 3 other crates, not 11: the image crate and what it
  needed are gone.

## 0.8.0

### All builds

- Streams whose compressed data is damaged are read up to the damage. Before,
  a part of what comes ahead of it was dropped too, so an image that only has
  a wrong checksum was left as it is; now it is recompressed.
- **Images could shrink too much if not all that draws them was seen.** An
  image drawn small in one place and large in another lost its detail if the
  large one was in the appearance of an annotation (a stamp, say), a tiling
  pattern, a glyph or a soft mask, in deeply nested forms, or on a page with
  something that cannot be read. Such images now keep their size.
- **The size of a page's units (`/UserUnit`) counts.** Before, images on
  pages with units larger than usual were made too small.
- **Small marks in color no longer turn gray.** A scan with nothing colored
  but a red seal or a line of a pen was taken for a gray image. Scans on paper
  with a visible tint keep it too. Such images are a little larger now.
- **Pages and other parts could be lost without a word.** An object with
  something in it that is not quite right (`/A#`, `--5`, `1e-05`, a number or
  a reference that is too large, a word that means nothing) was left out, and
  with it all that only it leads to, such as a page. These are read now as
  viewers read them. If an object that is needed cannot be read or is not
  where the document says, the document is put together from the objects in
  it if that is safe, and refused otherwise.
- An older copy no longer takes the place of an object that cannot be read.
- Objects that an update deleted no longer come back, such as an annotation
  that was removed; nor do old objects whose number is in use again.
- **Filters written in unusual ways are read right.** The parameters of a
  filter in a list or behind a reference, the predictor of TIFF files and rows
  of samples with less than 8 bits were ignored, so indexed images whose
  palette uses these came out in wrong colors, and an image could shrink too
  much. An empty list of filters no longer stands for no data. More images
  with predicted rows are recompressed.
- **Resources named `Thumb`, `Alternates` or `PieceInfo` are kept.** They were
  taken for thumbnails and the like, which only pages and images have.
  Versions of images for printing are kept too.
- Parameters for a filter that is not there no longer count once a stream is
  compressed, which made it unreadable.
- Documents made to take very long, with contents behind several filters that
  many pages share, no longer do.
- **Letters could be lost or swapped in Type 1 fonts.** Converting such a font
  to CFF went wrong if it has a glyph for each of the 256 codes, more glyphs
  than it says, a font matrix that is computed, or an encoding written in a
  less common way (with comments, with line breaks in other places, as a
  literal array). Encodings that are not understood, and glyphs whose path has
  no starting point, now leave the font as it is.
- Text no longer disappears if two fonts share a Type 1 program and one of them
  describes it in an unusual way.
- Fonts converted to CFF use its standard glyph names, as their encoding needs
  them to. They are a little smaller, too.
- **Glyphs could be lost or moved in TrueType fonts.** This was so for fonts
  whose outlines are not in the order of the glyphs, for fonts whose glyphs are
  found by name only (the names no longer matched the shortened font), and if
  subsets of a font that were merged place the same glyph differently.
- Documents with very long text in a font with a very long character map no
  longer take long.
- **Glyphs could be lost with `--subset-outlines`.** Text did not count, or
  not for the right glyphs, if viewers find its glyphs in a less common way:
  through another character map of the font, by the names of the glyphs, or as
  one of the characters that stand in for others (hyphens, no-break spaces,
  bullets for unused codes). The same goes for text in patterns and forms that
  use the fonts of what draws them, for text that no page draws but that may
  come to light, such as what a redaction puts in its place, and for fonts
  that do not say that they are fonts. Fonts with character maps that are not
  understood are kept whole now, as are those that something unknown refers
  to.
- Names that are written as objects of their own, such as the type of a font
  or a form, are read wherever they are used.
- Gray images in an RGB color space whose tones differ from those of sRGB,
  such as that of old Macs, no longer become lighter or darker.
- **Content streams are read more strictly.** An image drawn on a page after an
  inline image whose data contains ` EI ` could be taken for much smaller than
  it is and lose its detail. If a page has operators or numbers that viewers
  read in different ways, its images keep their size and fonts are not subset.
- Comments and whitespace in content streams are read wherever they may be.
- An inline image without a color space no longer ends in a panic.
- **Images could shrink too much on pages that are not found the usual way.**
  A page may take its resources from the page tree above it, and some files
  have pages that do not say that they are pages. Such pages did not count, so
  an image that is drawn small on another page was made too small for them.
- If the page tree is broken in ways that readers handle differently, images
  keep their size and fonts are not subset.
- A page under a very long chain of parents no longer ends in a stack
  overflow.
- Reading documents takes less memory.
- smallpeg 0.18: CMYK JPEGs with an Adobe segment that is cut off or in an
  unusual place are decoded to the colors that other decoders show, and
  thumbnails inside JPEG headers are removed.

### Rust crate

- **Far fewer dependencies.** The PDF object model is pdfdiet's own now, so
  the library needs 11 other crates, not 62.
- `ImageInfo::drawn_size` is also `None` if the size is not known for sure:
  if something other than the content of pages may draw the image, or if a page
  that uses it or the page tree cannot be read. Before, the size of the page
  was given in some of these cases.
- An encrypted document with an empty list of filters no longer ends in a
  panic in builds with overflow checks.

## 0.7.1

### All builds

- **Some images came out as colored noise.** Images stored without loss can
  have their rows predicted as in PNG files, as programs that put PNG files
  into a PDF often do. Rows that use the Average filter were read wrong, so
  an image with such rows was garbled if it was recompressed. All versions
  before this one are affected.

## 0.7.0

### All builds

- **A hybrid PDF that was updated could come out with old content.** Such a
  file has a cross-reference table for old readers and a stream (`/XRefStm`)
  for what they cannot read. If an update put a new copy of an object in an
  object stream, the copy from before the update was used. The stream of
  each section now counts before older sections.
- **An encrypted hybrid PDF could lose objects without a word**, or be
  refused as having no pages, if it was not updated.
- A hybrid PDF is refused if one of these streams cannot be read and objects
  could be lost or out of date without it. Before, only that of the last
  update mattered.
- The output no longer keeps the `/XRefStm` of a hybrid input, which leads
  nowhere in it.
- Slightly smaller output, most of all for small files and files with many
  objects: the cross-reference stream is compressed, and object streams
  hold more objects.
- A document with an unused object of a very large number no longer comes
  out unreadable for some viewers.
- A reference to an object that does not exist could lead to one that the
  output has for itself, and show its data as page content.
- Crafted files with very many parentheses in a string, or very many
  catalogs, no longer take long to write.

## 0.6.0

### All builds

- Streams whose `/Length` is wrong, missing or cannot be found are read up
  to where they end, as PDF viewers do, and the log says so. Their data was
  lost without a word before: a page could come out blank. A
  cross-reference stream must still have the right length.
- A PDF whose cross-reference table is in the wrong place or has wrong
  offsets is read by looking for its objects through the whole file, and the
  log says so. It is still refused if anything else is seen to be wrong with
  it, or if it was updated by appending to it: compressing it might pass an
  older or incomplete document off as the whole.
- `inspect` refuses a document that needs a password, as `compress` does,
  instead of listing no images.

## 0.5.3

### All builds

- **An updated PDF could come out with old content** (since 0.5.2). When
  the cross-reference table wrongly marks object 0 as in use, which many
  files do, and the file was updated by appending to it, the old copy of
  its first object was used in place of the new one. The copy that the
  table gives for an object now always counts.
- Documents are read by a loader of our own, which bounds the work a
  document may ask for as it is read, encrypted documents and
  cross-reference streams included. The bounds grow with the size of the
  file: 3 million values, 256 MB copied and 256 MB looked at, plus what the
  size accounts for. Object streams may hold 64 MB, as before. The
  output of 2,311 real documents is unchanged.
- Object streams that name an object twice, or name part of one, are read
  within these bounds instead of being refused. A document that would lose
  an object is refused, as before.
- A document with object numbers above 100 million is refused. It took ten
  seconds to write, and some came out broken.
- With `--strip-protection` (`strip_protection`), parts of a document
  could come out still encrypted or garbled:
  - strings in the dictionary of a stream, such as the palette of an
    indexed image, which then showed the wrong colors;
  - streams, strings and embedded files that the document says are not
    encrypted, or encrypted another way than the rest;
  - everything, when only the owner password was empty and a user
    password was set;
  - streams with `endobj` in their data.
- `--strip-protection` also takes the `/Crypt` filter out of what it
  decrypts: some viewers did not show images that kept it.
- A document that needs a password is reported as such when it has object
  streams, or when its encryption dictionary is not an object of its own.
  Both were reported as broken.
- smallpeg 0.17.3. JPEG images with a scan that holds only some of the
  color components can now be re-coded losslessly; they were left as they
  were. The output of 2,311 real documents is unchanged.

## 0.5.2

### All builds

- Loading a document now bounds what its object streams may cost. A few
  kilobytes of crafted object streams could make the loader parse the
  same data thousands of times over and hold gigabytes (several index
  entries naming one object, offsets pointing inside another object, or
  one run of characters holding millions of numbers). An object stream
  must now name distinct objects and parse cleanly, and the object
  streams of one document may hold at most 3 million tokens and 64 MB.
  When one is refused, the document is refused too, with the reason.
  The most any of 2,303 real documents held was 1.04 million tokens and
  2.1 MB, and none of them is refused. Encrypted documents are not
  covered yet.
- Cross-reference entries that all lead to one object are read as one
  copy of it. Each entry held its own copy until loading finished
  (2,000 entries to one 4 MB object: 8.5 GB).
- A stream whose PNG predictor parameters describe rows over 16 MB is
  not decoded: the rows were allocated from the parameters alone, before
  any data was read (600 bytes of input: 800 MB).
- Finding the objects nothing refers to any more takes linear time. A
  document of half a million objects spent a minute there.
- Output is unchanged for documents not affected by the above.

## 0.5.1

### Rust

- Embedded TrueType programs that are rebuilt (glyph slots dropped,
  layout tables dropped, subsets merged) are compressed on several
  threads (up to 8) in the native library and CLI, with the same output
  as before: documents with many embedded TrueType fonts run up to 40%
  faster. At most 64 MB of rebuilt programs wait to be compressed at a
  time. The WebAssembly build is unchanged (one thread).

### All builds

- smallpeg 0.17. Output is unchanged.
- A rebuilt TrueType program that deflate cannot shrink is now stored
  without a filter. It was labelled FlateDecode although its bytes stayed
  uncompressed, so no reader could decode it. Only a program made almost
  entirely of incompressible bytes was affected.
- Page and form content that fails to parse now counts toward the limit
  on how much content one pass over the document may parse, as content
  that parses does. A document with a great deal of such content reaches
  the limit sooner and takes the existing fallbacks (its images are
  downsampled less, its fonts are not subset).

## 0.5.0

### All builds

- Subroutines no glyph calls are emptied in embedded bare CFF font
  programs (Type1C and CID-keyed). Subset fonts often keep the whole
  font's subroutines although their few glyphs call a handful: a music
  score whose 14 such fonts carry them comes out at 78% of its original
  size instead of 95%. Every glyph draws the same (subroutine numbers and
  charstrings are unchanged); a font this cannot follow exactly is left
  as it is. The log reports each program as
  `font program N G: CFF K uncalled subroutines emptied (A -> B bytes uncompressed)`.

## 0.4.0

### Rust

- Images are processed on several threads (up to 8) in the native
  library and CLI, with the same output as before: about twice as fast
  on image-heavy documents. Images run together only while their pixels
  add up to at most 100 million, the limit for a single image (a JPEG
  counts its own frame size if larger than declared), so peak memory
  stays close to what one large image already needs. Images that read
  other images (a soft mask, a palette stored in an image) wait for them
  as before. The WebAssembly build is unchanged (one thread).

### All builds

- A document whose object stream cannot be read (it does not parse, or
  inflates past the limit) is no longer compressed. The loader drops such
  a stream with every object in it, so the output would have lost them,
  and a signature stored there would have gone unnoticed. It now fails as
  an invalid PDF (`invalid-pdf` in npm).
- An image that also serves as the lookup table of an `/Indexed` color
  space (its bytes are another image's palette) is now left as it is.
  Recompressing it changed that palette, so the other image was drawn in
  the wrong colors. The log reports it as
  `skip obj N G: also an Indexed lookup table`.
- smallpeg 0.16. Output is unchanged.

### Command-line tools

- Both command-line tools write the output to a temporary file next to it
  and rename it into place, so a failed write never leaves a truncated
  file, even when `-o` names the input. A symlinked output is followed,
  and an existing file keeps its permissions.

## 0.3.0

### npm

- `@sawapi/pdfdiet/worker` runs `compress` and `inspect` in a Web
  Worker. `createWorker()` returns the same functions returning promises,
  plus `ready` and `terminate()`; errors arrive as the same classes,
  `PdfdietError` with its `reason`. The website uses it.
- After a WebAssembly error (a trap, such as running out of memory) the
  worker stops and rejects later calls, instead of reusing a module that
  may be in an inconsistent state.

### All builds

- Signed documents: usage-rights and certification signatures referenced
  only from the catalog's `/Perms`, signature dictionaries without `/Type`,
  and an indirect `/SigFlags` are now recognized, so such documents are
  refused unless signatures may be broken.
- Hardening against hostile documents, from a source review. Output for
  ordinary documents is unchanged.
  - 1-bit images wider or taller than 65535 pixels are left alone, as on
    every other image path, and CCITT encoding stops as soon as it is no
    smaller than the original.
  - Embedded TrueType fonts whose table directory repeats a tag, or whose
    tables claim more bytes than the font holds, are not rebuilt.
  - With `subsetOutlines`, a TrueType font whose glyph offsets go
    backwards is left whole.
  - Type 1 glyphs over the Type 2 limit of 96 hints are rejected without
    quadratic work, and glyph ordering is linear.
  - Content walks count the bytes inflated from forms (1 GiB per walk),
    not only their parse cost.
  - Offset checks in the CFF and TrueType readers no longer rely on
    additions that can wrap in the 32-bit WebAssembly build.
- Both command-line tools escape control characters in what they print
  (names in the log and the image table come from the document), so a
  crafted PDF cannot send escape sequences to the terminal.
- smallpeg 0.15: fixes a panic on crafted Huffman frequency patterns,
  rejects progressive JPEGs whose successive-approximation scans are out of
  order (such images are now left as they are), and keeps APPn/COM segments
  that follow the frame header in place. Output for ordinary documents is
  unchanged.

### Website

- A document refused for its owner password (restrictions on printing,
  copying or editing) now offers a button to remove the restrictions and
  compress it. The choice is per file, and the result says the
  restrictions were removed. Encrypted and signed documents are still
  never processed on the page.
- A Content-Security-Policy limits the page to its own scripts, styles
  and workers.

## 0.2.0

### npm

- A typed JavaScript API replaces the raw bindings. `compress(input,
  options)` takes an options object (`dpi`, `quality`, `subsetOutlines`,
  `stripJpegMetadata`, `stripProtection`, `breakSignatures`) and returns a
  plain object (`output`, `log` as lines, `imagesTotal`,
  `imagesRecompressed`); `inspect(input)` returns the images as data;
  documents that are not processed throw `PdfdietError` with a `reason`.
  The browser build is `import { init, compress } from
  "@sawapi/pdfdiet/web"`. This replaces `compress_pdf` and `inspect_pdf`.
- The browser build loads with `await init()` (the default export) or
  `initSync(bytes)`; the 0.1.x forms `init({ module_or_path })` and
  `initSync({ module })` are still accepted. The Node build has the same
  three as no-ops, so browser code also runs under Node.
- The package is ESM with type declarations (TypeScript 5.7 or later);
  `require()` needs Node 22.12 or later.
- CLI: `--strip-protection` and `--break-signatures`, as in the Rust CLI.
  A refused or unparsable document, or a file that cannot be read or
  written, prints a one-line error; `--dpi` and `--quality` are checked (an
  out-of-range quality used to wrap around silently).

### Documentation

- The READMEs follow the usual crate and npm layout (install, example,
  features, requirements), with the details moved to `docs/`: what it
  does, the command line, safety, limitations, the JavaScript API and
  development. The website's code samples are syntax-colored.

### Rust

- `CompressOptions`, `CompressStats`, `Error` and `Refusal` are
  `#[non_exhaustive]`, so later options and outcomes are not breaking
  changes. Build options with the setters:
  `CompressOptions::default().target_dpi(200.0).subset_outlines(true)`.
- lopdf types are no longer part of the API: `Error::Pdf` holds an opaque
  `PdfError` (with no `From<lopdf::Error>`), `inspect_bytes` returns
  `Error`, and `compress_document`,
  `collect_images`, `load_options`, `compact_save_options`, `Extent` and
  the `ccitt` module are private. `compress_bytes` and `inspect_bytes` are
  the entry points.
- `ImageInfo` has typed accessors (`object_id`, `width`, `height`,
  `bits_per_component`, `color_space`, `components`, `filters`,
  `stream_len`, `drawn_size`) instead of public fields; `dpi()` returns
  `None` when the pixel size is missing or invalid; `dpi_label` is private.
- `Refusal` messages no longer name CLI flags (the CLI adds the hint), so
  they read right from the library too.
- CLI: `--quality` must be 1-100 and `--dpi` positive.
- Built on smallpeg 0.14.
- Output PDFs are byte-for-byte the same as 0.1.1.

## 0.1.1

- The npm package is `@sawapi/pdfdiet` (`npx @sawapi/pdfdiet ...`); the
  command it installs is still `pdfdiet`. The README now says so.
- Package metadata points to the landing page,
  https://sawapi.github.io/pdfdiet/.
- The WebAssembly module is size-optimized: 1.8 MB down to 1.4 MB.
- Releases are published from CI with trusted publishing.
- The library and CLI forbid unsafe code.

## 0.1.0

First public release.

- `pdfdiet compress`: measured-DPI image downsampling and recompression
  (gray, RGB, CMYK, palette and bilevel images; soft masks and
  premultiplied-alpha pairs kept consistent), lossless JPEG re-optimization,
  font subset merging and union, unused font table and glyph removal,
  Type 1 to CFF conversion, structural deduplication and object streams.
- Opt-ins: `--subset-outlines` (drop unused glyph outlines),
  `--strip-jpeg-metadata` (remove EXIF/GPS, XMP and other JPEG metadata
  losslessly), `--strip-protection`, `--break-signatures`.
- `pdfdiet inspect`: list images with their measured effective DPI.
- Library API (`compress_bytes`, `inspect_bytes`), usable without the CLI
  via `default-features = false`.
- Hard limits on decompression, image headers, content walks and font
  program execution for untrusted input.
