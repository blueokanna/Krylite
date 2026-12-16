import java.nio.file.Path;
import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.SQLException;
import org.sqlite.SQLiteConfig;
import org.sqlite.SQLiteOpenMode;

class Connect {
    private static final String PUT = """
        INSERT INTO readings(client, value) VALUES (?, ?)
        ON CONFLICT(client) DO UPDATE SET value = excluded.value
        """;

    public static void main(String[] args) throws SQLException {
        if (args.length != 1) throw new IllegalArgumentException("usage: Connect PATH");
        var config = new SQLiteConfig();
        config.resetOpenMode(SQLiteOpenMode.CREATE);
        config.setBusyTimeout(5000);
        var filename = Path.of(args[0]).toAbsolutePath().toUri().toASCIIString();
        try (var db = DriverManager.getConnection("jdbc:sqlite:" + filename, config.toProperties())) {
            try (var statement = db.createStatement()) {
                statement.execute("PRAGMA synchronous = FULL");
                statement.execute("PRAGMA foreign_keys = ON");
                statement.execute("PRAGMA trusted_schema = OFF");
            }
            write(db, 42, true);
            write(db, 99, false);
            try (var select = db.prepareStatement("SELECT value FROM readings WHERE client = ?")) {
                select.setString(1, "java");
                try (var row = select.executeQuery()) {
                    if (!row.next() || row.getInt(1) != 42) throw new SQLException("java: expected 42");
                }
            }
        }
        System.out.println("java = 42");
    }

    private static void write(Connection db, int value, boolean commit) throws SQLException {
        db.setAutoCommit(false);
        try (var put = db.prepareStatement(PUT)) {
            put.setString(1, "java");
            put.setInt(2, value);
            put.executeUpdate();
            if (commit) db.commit();
            else db.rollback();
        } catch (SQLException error) {
            try { db.rollback(); }
            catch (SQLException rollbackError) { error.addSuppressed(rollbackError); }
            throw error;
        }
        db.setAutoCommit(true);
    }
}
