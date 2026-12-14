plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
}

android {
    namespace = "com.axiosozo.preview.mobile"
    compileSdk = 36

    defaultConfig {
        applicationId = "com.axiosozo.preview.mobile"
        minSdk = 28
        targetSdk = 36
        versionCode = 1
        versionName = "0.1.0"
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
    }

    sourceSets {
        getByName("main") {
            // mobile/shared/garden.html is shared with iOS; served as asset "garden.html".
            assets.directories.add(rootProject.file("../shared").path)
        }
    }
}

dependencies {
    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.activity.compose)
    implementation(libs.androidx.compose.ui)
    implementation(libs.androidx.compose.foundation)
    implementation(libs.androidx.compose.material3)

    // Keep transitive versions reproducible with the offline Android SDK cache.
    constraints {
        implementation("androidx.lifecycle:lifecycle-runtime-compose:2.10.0")
        implementation("androidx.startup:startup-runtime:1.2.0")
        implementation("androidx.savedstate:savedstate:1.4.0")
        implementation("androidx.profileinstaller:profileinstaller:1.4.1")
        implementation("org.jetbrains.kotlinx:kotlinx-serialization-core:1.11.0")
    }

    testImplementation(libs.junit)
}
