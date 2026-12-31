plugins {
    id("com.android.application")
}

android {
    namespace = "dev.thegn.mobile"
    compileSdk = 36
    buildToolsVersion = "36.0.0"
    ndkVersion = "28.2.13676358"

    defaultConfig {
        applicationId = "dev.thegn.mobile"
        minSdk = 26
        targetSdk = 36
        versionCode = 1
        versionName = "0.1.0"
    }
}

/** Copies the GUI's third-party notices into the APK assets. A missing file fails the build. */
abstract class PackageNotices : DefaultTask() {
    @get:InputFile
    @get:PathSensitive(PathSensitivity.NONE)
    abstract val notices: RegularFileProperty

    @get:OutputDirectory
    abstract val outputDir: DirectoryProperty

    @TaskAction
    fun copy() {
        val source = notices.get().asFile
        source.copyTo(outputDir.get().file(source.name).asFile, overwrite = true)
    }
}

androidComponents {
    onVariants { variant ->
        val packageNotices = tasks.register<PackageNotices>("${variant.name}PackageNotices") {
            // gui/THIRD_PARTY_NOTICES.md, written by `just third-party-notices`.
            notices.set(rootProject.layout.projectDirectory.file("../../THIRD_PARTY_NOTICES.md"))
        }
        variant.sources.assets?.addGeneratedSourceDirectory(packageNotices, PackageNotices::outputDir)
    }
}
