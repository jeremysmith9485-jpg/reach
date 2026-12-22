plugins {
    id("com.android.application") version "8.9.1" apply false
    id("org.jetbrains.kotlin.android") version "2.1.20" apply false
    id("org.jetbrains.kotlin.plugin.compose") version "2.1.20" apply false
}

val customBuildRoot = providers.gradleProperty("reachBuildRoot").orNull
if (!customBuildRoot.isNullOrBlank()) {
    val rootOut = rootProject.file(customBuildRoot)
    allprojects {
        layout.buildDirectory.set(java.io.File(rootOut, name))
    }
}
