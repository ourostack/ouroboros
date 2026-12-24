// The image at `from` as a JPEG at `to`: turned the right way up, at most 1600 pixels on a side.
ObjC.import("ImageIO");
function run([from, to]) {
  const source = $.CGImageSourceCreateWithURL($.NSURL.fileURLWithPath(from), $());
  const picture = $.CGImageSourceCreateThumbnailAtIndex(source, 0, $({
    kCGImageSourceCreateThumbnailFromImageAlways: true,
    kCGImageSourceCreateThumbnailWithTransform: true,
    kCGImageSourceThumbnailMaxPixelSize: 1600,
  }));
  const file = $.CGImageDestinationCreateWithURL($.NSURL.fileURLWithPath(to), $("public.jpeg"), 1, $());
  $.CGImageDestinationAddImage(file, picture, $());
  if (!$.CGImageDestinationFinalize(file)) throw new Error("macOS can't read this image");
}
