declare module "libheif-js/wasm-bundle" {
  import type {
    MainModule, heif_chroma, heif_colorspace, heif_context, heif_error, heif_image, heif_image_handle,
  } from "libheif-js/libheif-wasm/libheif"

  // The bundled entry point uses the same bindings, but the generated types
  // leave the results of the two JavaScript adapters untyped.
  const heif: Omit<MainModule, "heif_js_context_get_primary_image_handle" | "heif_js_decode_image2"> & {
    heif_js_context_get_primary_image_handle(context: heif_context): heif_image_handle | heif_error
    heif_js_decode_image2(handle: heif_image_handle, colorspace: heif_colorspace, chroma: heif_chroma): heif_error | {
      image: heif_image & { $$: { ptr: number } }
      channels: Array<{ data: Uint8Array; width: number; height: number; stride: number }>
    }
  }
  export = heif
}
