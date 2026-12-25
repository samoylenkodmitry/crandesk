plugins {
    id("com.android.application")
    id("dev.cranpose.android")
}

cranpose {
    workspaceRoot.set("../..")
    cargoPackage.set("crandesk-app")
    label.set("CranDesk")
    features.set(listOf("android"))
}

android {
    namespace = "dev.crandesk.app"
    compileSdk = 37

    defaultConfig {
        applicationId = "dev.crandesk.app"
        minSdk = 24
        targetSdk = 36
        versionCode = 1
        versionName = "0.1.0"
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }
}
