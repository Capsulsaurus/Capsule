package com.justin13888.capsule

import org.w3c.dom.Element
import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/**
 * What the app tells Android's backup: nothing it stores leaves the device, by cloud backup or by a
 * transfer to a new device, an iPhone included. Read from the sources the APK is built from; that
 * the platform obeys them is its documented behaviour and needs a device to see.
 */
class BackupRulesTest {
    /** Every place the platform lets a rule name. `root` holds the library's no-backup directory. */
    private val domains =
        setOf("root", "file", "database", "sharedpref", "external")
            .flatMap { if (it == "external") listOf(it) else listOf(it, "device_$it") }
            .toSet()

    private fun parse(path: String): Element =
        DocumentBuilderFactory
            .newInstance()
            .newDocumentBuilder()
            .parse(File("src/main/$path"))
            .documentElement

    private fun Element.children(): List<Element> = (0 until childNodes.length).map(childNodes::item).filterIsInstance<Element>()

    /** Holds a set of rules to excluding everything: one `<include>` would bring its files back. */
    private fun assertExcludesEverything(rules: Element) {
        assertEquals(setOf("exclude"), rules.children().map { it.tagName }.toSet(), rules.tagName)
        assertTrue(rules.children().all { it.getAttribute("path") == "." }, rules.tagName)
        assertEquals(domains, rules.children().map { it.getAttribute("domain") }.toSet(), rules.tagName)
    }

    @Test
    fun `the manifest turns backup off and names both rule files`() {
        val app = parse("AndroidManifest.xml").children().single { it.tagName == "application" }
        assertEquals("false", app.getAttribute("android:allowBackup"))
        assertEquals("@xml/backup_rules", app.getAttribute("android:fullBackupContent"))
        assertEquals("@xml/data_extraction_rules", app.getAttribute("android:dataExtractionRules"))
    }

    @Test
    fun `Android 11 and earlier back up nothing`() {
        assertExcludesEverything(parse("res/xml/backup_rules.xml"))
    }

    @Test
    fun `Android 12 and later neither back up nor transfer anything`() {
        val sections = parse("res/xml/data_extraction_rules.xml").children()
        assertEquals(listOf("cloud-backup", "device-transfer", "cross-platform-transfer"), sections.map { it.tagName })
        assertEquals("ios", sections.last().getAttribute("platform"))
        sections.forEach(::assertExcludesEverything)
    }

    @Test
    fun `the library and its secret stay in the no-backup directory`() {
        val graph = File("src/main/kotlin/com/justin13888/capsule/workspace/WorkspaceGraph.kt").readText()
        for (name in listOf("library", "library-unlock.sealed", "library-software-keys")) {
            assertTrue("File(app.noBackupFilesDir, \"$name\")" in graph, name)
        }
    }
}
