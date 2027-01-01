// The image at `from` as a JPEG (or a PNG, when `to` ends in .png) at `to`: turned the right way
// up, at most `side` pixels on a side, 1600 unless given.
ObjC.import("ImageIO");
function run([from, to, side]) {
  const source = $.CGImageSourceCreateWithURL($.NSURL.fileURLWithPath(from), $());
  const picture = $.CGImageSourceCreateThumbnailAtIndex(source, 0, $({
    kCGImageSourceCreateThumbnailFromImageAlways: true,
    kCGImageSourceCreateThumbnailWithTransform: true,
    kCGImageSourceThumbnailMaxPixelSize: Number(side || 1600),
  }));
  const type = to.endsWith(".png") ? "public.png" : "public.jpeg";
  const file = $.CGImageDestinationCreateWithURL($.NSURL.fileURLWithPath(to), $(type), 1, $());
  $.CGImageDestinationAddImage(file, picture, $());
  if (!$.CGImageDestinationFinalize(file)) throw new Error("macOS can't read this image");
}
