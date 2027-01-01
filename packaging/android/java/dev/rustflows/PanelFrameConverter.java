package dev.rustflows;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.IntBuffer;

/**
 * High-throughput pure-Java BGRA->ARGB pixel conversion helper used by
 * {@link RustFlowsPanelActivity} off the UI draw lock, and tested/benchmarked directly on JVM.
 *
 * <p>On little-endian Android/Quest CPUs, BGRA bytes {@code [B, G, R, A]} read as a little-endian
 * 32-bit int equal {@code 0xAARRGGBB} directly (Android {@code Bitmap.Config.ARGB_8888} packed
 * int format). Reading via a bulk little-endian {@link IntBuffer} avoids per-byte JNI/ByteBuffer
 * overhead while forcing opaque alpha ({@code 0xFF000000}).
 */
final class PanelFrameConverter {
    private PanelFrameConverter() {}

    /**
     * Converts a Direct/heap BGRA {@link ByteBuffer} into packed {@code 0xAARRGGBB} ints.
     *
     * @return {@code true} if valid and converted; {@code false} on invalid dimensions/capacity.
     */
    static boolean bgraBufferToArgb(int width, int height, ByteBuffer bgra, int[] dstArgb) {
        if (width <= 0 || height <= 0 || bgra == null || dstArgb == null) {
            return false;
        }
        long pixelsLong = (long) width * (long) height;
        if (pixelsLong <= 0 || pixelsLong > Integer.MAX_VALUE / 4) {
            return false;
        }
        int pixels = (int) pixelsLong;
        int needBytes = pixels * 4;
        if (bgra.capacity() < needBytes || dstArgb.length < pixels) {
            return false;
        }
        ByteBuffer view = bgra.duplicate();
        view.clear();
        view.limit(needBytes);
        view.order(ByteOrder.LITTLE_ENDIAN);
        IntBuffer ints = view.asIntBuffer();
        ints.get(dstArgb, 0, pixels);
        for (int i = 0; i < pixels; i++) {
            dstArgb[i] |= 0xFF000000;
        }
        return true;
    }

    /**
     * Converts a BGRA {@code byte[]} into packed {@code 0xAARRGGBB} ints.
     */
    static boolean bgraBytesToArgb(int width, int height, byte[] bgra, int[] dstArgb) {
        if (width <= 0 || height <= 0 || bgra == null || dstArgb == null) {
            return false;
        }
        long pixelsLong = (long) width * (long) height;
        if (pixelsLong <= 0 || pixelsLong > Integer.MAX_VALUE / 4) {
            return false;
        }
        int pixels = (int) pixelsLong;
        if (bgra.length < pixels * 4 || dstArgb.length < pixels) {
            return false;
        }
        for (int i = 0, p = 0; i < pixels; i++, p += 4) {
            int b = bgra[p] & 0xFF;
            int g = bgra[p + 1] & 0xFF;
            int r = bgra[p + 2] & 0xFF;
            dstArgb[i] = 0xFF000000 | (r << 16) | (g << 8) | b;
        }
        return true;
    }

    /**
     * Converts ONLY a dirty sub-rectangle {@code (rx, ry, rw, rh)} from a full-frame Direct BGRA
     * {@link ByteBuffer} directly into the corresponding region of a canonical full-frame ARGB
     * {@code int[]} buffer, avoiding 2M-pixel conversion when only sparse tiles changed.
     */
    static boolean bgraBufferRectToArgb(
            int fullW,
            int fullH,
            ByteBuffer bgra,
            int rx,
            int ry,
            int rw,
            int rh,
            int[] dstFullArgb) {
        if (fullW <= 0
                || fullH <= 0
                || rw <= 0
                || rh <= 0
                || rx < 0
                || ry < 0
                || rx + rw > fullW
                || ry + rh > fullH
                || bgra == null
                || dstFullArgb == null) {
            return false;
        }
        long fullPixels = (long) fullW * (long) fullH;
        if (fullPixels <= 0 || fullPixels > Integer.MAX_VALUE / 4) {
            return false;
        }
        if (bgra.capacity() < (int) (fullPixels * 4) || dstFullArgb.length < (int) fullPixels) {
            return false;
        }
        ByteBuffer view = bgra.duplicate();
        view.order(ByteOrder.LITTLE_ENDIAN);
        for (int row = 0; row < rh; row++) {
            int y = ry + row;
            int dstOff = y * fullW + rx;
            int byteOff = dstOff * 4;
            view.limit(byteOff + rw * 4);
            view.position(byteOff);
            IntBuffer rowInts = view.asIntBuffer();
            rowInts.get(dstFullArgb, dstOff, rw);
            for (int x = 0; x < rw; x++) {
                dstFullArgb[dstOff + x] |= 0xFF000000;
            }
        }
        return true;
    }
}
