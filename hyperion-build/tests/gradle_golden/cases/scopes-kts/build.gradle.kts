plugins { java }
repositories { mavenCentral() }
dependencies {
    implementation("com.example:alpha:1.0")
    implementation("com.example:delta:1.0")
    compileOnly("com.example:annotations:1.0")
    runtimeOnly("com.example:driver:1.0")
    testImplementation("com.example:testlib:1.0")
}
