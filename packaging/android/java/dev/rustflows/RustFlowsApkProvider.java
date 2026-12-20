package dev.rustflows;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.content.Context;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;

import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.util.List;

/**
 * Minimal zero-dependency read-only {@link ContentProvider} that grants the Android / Meta Quest
 * system package installer read access to SHA-256-verified APK files inside
 * {@code <filesDir>/updates/}.
 */
public class RustFlowsApkProvider extends ContentProvider {
    static final String AUTHORITY = "dev.rustflows.apkprovider";
    private static final String APK_MIME = "application/vnd.android.package-archive";
    private static final String[] DEFAULT_COLUMNS = {
            OpenableColumns.DISPLAY_NAME,
            OpenableColumns.SIZE
    };

    @Override
    public boolean onCreate() {
        return true;
    }

    private File resolveFile(Uri uri) throws FileNotFoundException {
        Context ctx = getContext();
        if (ctx == null || uri == null) {
            throw new FileNotFoundException("Missing provider context or URI");
        }
        List<String> segments = uri.getPathSegments();
        if (segments == null || segments.size() != 2) {
            throw new FileNotFoundException("Invalid provider URI path");
        }
        String bucket = segments.get(0);
        String name = segments.get(1);
        if (name == null
                || name.isEmpty()
                || name.contains("/")
                || name.contains("\\")
                || name.contains("..")) {
            throw new FileNotFoundException("Invalid file name");
        }
        File baseDir;
        if ("updates".equals(bucket)) {
            if (!name.endsWith(".apk")) {
                throw new FileNotFoundException("Invalid APK file name");
            }
            baseDir = new File(ctx.getFilesDir(), "updates");
        } else if ("clipboard".equals(bucket)) {
            if (!name.endsWith(".png")) {
                throw new FileNotFoundException("Invalid clipboard PNG name");
            }
            baseDir = new File(ctx.getFilesDir(), "clipboard");
        } else if ("downloads".equals(bucket)) {
            baseDir = new File(ctx.getFilesDir(), "downloads");
        } else {
            throw new FileNotFoundException("Unsupported URI bucket");
        }
        File candidate = new File(baseDir, name);
        try {
            File canonicalDir = baseDir.getCanonicalFile();
            File canonicalFile = candidate.getCanonicalFile();
            File parent = canonicalFile.getParentFile();
            if (parent == null || !parent.equals(canonicalDir) || !canonicalFile.isFile()) {
                throw new FileNotFoundException("File not found in allowed directory");
            }
            return canonicalFile;
        } catch (IOException e) {
            throw new FileNotFoundException("Cannot resolve file path");
        }
    }

    @Override
    public ParcelFileDescriptor openFile(Uri uri, String mode) throws FileNotFoundException {
        if (mode == null || !"r".equals(mode)) {
            throw new SecurityException("RustFlowsApkProvider is read-only");
        }
        File file = resolveFile(uri);
        return ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY);
    }

    @Override
    public String getType(Uri uri) {
        if (uri == null) {
            return APK_MIME;
        }
        String s = uri.toString().toLowerCase(java.util.Locale.ROOT);
        if (s.endsWith(".png")) {
            return "image/png";
        }
        if (s.endsWith(".jpg") || s.endsWith(".jpeg")) {
            return "image/jpeg";
        }
        if (s.endsWith(".pdf")) {
            return "application/pdf";
        }
        if (s.endsWith(".txt") || s.endsWith(".log") || s.endsWith(".md")) {
            return "text/plain";
        }
        if (s.endsWith(".apk")) {
            return APK_MIME;
        }
        return "application/octet-stream";
    }

    @Override
    public Cursor query(
            Uri uri,
            String[] projection,
            String selection,
            String[] selectionArgs,
            String sortOrder) {
        File file;
        try {
            file = resolveFile(uri);
        } catch (FileNotFoundException e) {
            return new MatrixCursor(DEFAULT_COLUMNS, 0);
        }
        String[] cols = (projection != null && projection.length > 0) ? projection : DEFAULT_COLUMNS;
        MatrixCursor cursor = new MatrixCursor(cols, 1);
        Object[] row = new Object[cols.length];
        for (int i = 0; i < cols.length; i++) {
            if (OpenableColumns.DISPLAY_NAME.equals(cols[i])) {
                row[i] = file.getName();
            } else if (OpenableColumns.SIZE.equals(cols[i])) {
                row[i] = file.length();
            }
        }
        cursor.addRow(row);
        return cursor;
    }

    @Override
    public Uri insert(Uri uri, ContentValues values) {
        throw new UnsupportedOperationException("Read-only provider");
    }

    @Override
    public int delete(Uri uri, String selection, String[] selectionArgs) {
        throw new UnsupportedOperationException("Read-only provider");
    }

    @Override
    public int update(Uri uri, ContentValues values, String selection, String[] selectionArgs) {
        throw new UnsupportedOperationException("Read-only provider");
    }
}
