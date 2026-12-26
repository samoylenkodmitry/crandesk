package dev.crandesk.app;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Bundle;
import android.util.Log;

/**
 * Translucent helper Activity that requests Android {@code MediaProjection} screen-capture consent
 * for Variant 1 (standalone in-app host) without modifying {@code CranposeActivity}.
 */
public final class CranDeskShareActivity extends Activity {
    private static final String TAG = "CranDeskShareActivity";
    private static final int REQ_CAPTURE = 49970;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        MediaProjectionManager mgr =
                (MediaProjectionManager) getSystemService(Context.MEDIA_PROJECTION_SERVICE);
        if (mgr == null) {
            Log.e(TAG, "MediaProjectionManager unavailable");
            finish();
            return;
        }
        startActivityForResult(mgr.createScreenCaptureIntent(), REQ_CAPTURE);
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQ_CAPTURE && resultCode == RESULT_OK && data != null) {
            Intent svc = new Intent(this, CranDeskCaptureService.class);
            svc.setAction(CranDeskCaptureService.ACTION_START);
            svc.putExtra(CranDeskCaptureService.EXTRA_RESULT_CODE, resultCode);
            svc.putExtra(CranDeskCaptureService.EXTRA_RESULT_DATA, data);
            if (Build.VERSION.SDK_INT >= 26) {
                startForegroundService(svc);
            } else {
                startService(svc);
            }
        } else {
            Log.i(TAG, "Screen share consent declined (resultCode=" + resultCode + ")");
        }
        finish();
    }
}
