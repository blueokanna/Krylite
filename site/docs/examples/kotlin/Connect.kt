import java.nio.file.Path
import java.sql.Connection
import java.sql.DriverManager
import java.sql.SQLException
import org.sqlite.SQLiteConfig
import org.sqlite.SQLiteOpenMode

private const val CLIENT = "kotlin"
private val put = """
    INSERT INTO readings(client, value) VALUES (?, ?)
    ON CONFLICT(client) DO UPDATE SET value = excluded.value
""".trimIndent()

fun main(args: Array<String>) {
    require(args.size == 1) { "usage: ConnectKt PATH" }
    require(args[0].isNotEmpty()) { "expected a filesystem path" }

    val config = SQLiteConfig().apply {
        resetOpenMode(SQLiteOpenMode.CREATE)
        setBusyTimeout(5000)
    }
    val filename = Path.of(args[0]).toAbsolutePath().toUri().toASCIIString()
    DriverManager.getConnection("jdbc:sqlite:$filename", config.toProperties()).use { db ->
        db.createStatement().use { statement ->
            statement.execute("PRAGMA synchronous = FULL")
            statement.execute("PRAGMA foreign_keys = ON")
            statement.execute("PRAGMA trusted_schema = OFF")
        }
        writeReading(db, 42, commit = true)
        writeReading(db, 99, commit = false)
        db.prepareStatement("SELECT value FROM readings WHERE client = ?").use { select ->
            select.setString(1, CLIENT)
            select.executeQuery().use { row ->
                if (!row.next() || row.getLong(1) != 42L) {
                    throw SQLException("$CLIENT: expected 42 after rollback")
                }
            }
        }
    }
    println("$CLIENT = 42")
}

private fun writeReading(db: Connection, value: Long, commit: Boolean) {
    db.autoCommit = false
    try {
        db.prepareStatement(put).use { statement ->
            statement.setString(1, CLIENT)
            statement.setLong(2, value)
            statement.executeUpdate()
        }
        if (commit) db.commit() else db.rollback()
    } catch (error: SQLException) {
        try {
            db.rollback()
        } catch (rollbackError: SQLException) {
            error.addSuppressed(rollbackError)
        }
        throw error
    }
    db.autoCommit = true
}
