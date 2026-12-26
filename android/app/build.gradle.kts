plugins {
    id("com.android.application")
    id("dev.cranpose.android")
}

cranpose {
    workspaceRoot.set("../..")
    cargoPackage.set("crandesk-app")
    label.set("CranDesk")
    features.set(listOf("android"))
    debugAbis.set(listOf("arm64-v8a"))
    releaseAbis.set(listOf("arm64-v8a"))
}

val releaseKeystorePath = System.getenv("CRANDESK_ANDROID_KEYSTORE")?.takeIf { it.isNotBlank() }

android {
    namespace = "dev.crandesk.app"
    compileSdk = 37

    defaultConfig {
        applicationId = "dev.crandesk.app"
        minSdk = 24
        targetSdk = 36
        versionCode = providers.gradleProperty("crandeskVersionCode").orNull?.toIntOrNull() ?: 1
        versionName = providers.gradleProperty("crandeskVersionName").orNull ?: "0.1.0"
    }

    if (releaseKeystorePath != null) {
        signingConfigs {
            create("release") {
                storeFile = file(releaseKeystorePath)
                storePassword = System.getenv("CRANDESK_ANDROID_KEYSTORE_PASSWORD") ?: ""
                keyAlias = System.getenv("CRANDESK_ANDROID_KEY_ALIAS") ?: ""
                keyPassword = System.getenv("CRANDESK_ANDROID_KEY_PASSWORD")
                    ?: System.getenv("CRANDESK_ANDROID_KEYSTORE_PASSWORD")
                    ?: ""
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = if (releaseKeystorePath != null) {
                signingConfigs.getByName("release")
            } else {
                signingConfigs.getByName("debug")
            }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}
