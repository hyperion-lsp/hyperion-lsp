plugins { java }
repositories { mavenCentral() }
dependencies {
    // alpha brings beta 1.0 and gamma brings beta 2.0. The strict version
    // from the catalog holds beta at 1.5.
    implementation(libs.alpha)
    implementation(libs.beta)
    implementation(libs.bundles.extra)
}
