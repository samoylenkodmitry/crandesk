package dev.crandesk.app;

import android.Manifest;
import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Bundle;
import android.util.Log;

/**
 * Translucent helper Activity that handles Android {@code MediaProjection} screen-capture consent
 * and Android 12+ Bluetooth runtime permissions without modifying {@code CranposeActivity}.
 */
public final class CranDeskShareActivity extends Activity {
    private static final String TAG = "CranDeskShareActivity";
    private static final int REQ_CAPTURE = 49970;
    private static final int REQ_BT_PERMS = 49971;

    public static final String ACTION_START_CAPTURE = "dev.crandesk.app.ACTION_START_CAPTURE";
    public static final String ACTION_REQUEST_BT_HID = "dev.crandesk.app.ACTION_REQUEST_BT_HID";

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        String action = getIntent() != null ? getIntent().getAction() : null;
        if (ACTION_REQUEST_BT_HID.equals(action)) {
            if (Build.VERSION.SDK_INT >= 31) {
                requestPermissions(new String[] {
                        Manifest.permission.BLUETOOTH_CONNECT,
                        Manifest.permission.BLUETOOTH_ADVERTISE,
                }, REQ_BT_PERMS);
                return;
            }
            CranDeskBtHidService.start(this);
            finish();
            return;
        }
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
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        if (requestCode == REQ_BT_PERMS) {
            boolean granted = grantResults != null && grantResults.length > 0
                    && grantResults[0] == PackageManager.PERMISSION_GRANTED;
            if (granted) {
                CranDeskBtHidService.start(this);
            } else {
                Log.i(TAG, "Bluetooth permission declined for BT HID bridge");
            }
        }
        finish();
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
