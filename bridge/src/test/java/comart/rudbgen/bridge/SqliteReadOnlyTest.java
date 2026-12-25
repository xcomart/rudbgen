package comart.rudbgen.bridge;

import com.google.gson.JsonObject;
import comart.rudbgen.bridge.support.H2;
import comart.rudbgen.bridge.support.Resp;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Properties;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * A read-only session on SQLite, through its real driver.
 *
 * <p>That driver refuses {@code setReadOnly} once it is connected, so a session
 * that asked only then - every session rudbgen opens - could not be opened at
 * all.
 */
class SqliteReadOnlyTest {

    private static final String DRIVER = "org.sqlite.JDBC";

    @TempDir
    Path dir;

    private Path db;

    @BeforeEach
    void createDatabase() {
        db = dir.resolve("app.db");
        long s = open("jdbc:sqlite:" + db, false, null).num("session");
        H2.exec(s, "create table t(id integer)");
        H2.exec(s, "insert into t values (7)");
        H2.close(s);
    }

    private static Resp open(String url, boolean readOnly, JsonObject props) {
        JsonObject req = new JsonObject();
        req.addProperty("url", url);
        req.addProperty("driver_class", DRIVER);
        req.addProperty("read_only", readOnly);
        req.addProperty("auto_commit", !readOnly);
        if (props != null) {
            req.add("props", props);
        }
        return H2.call(Ops.OPEN_SESSION, 0, 0, req);
    }

    /** Reads through a read-only session on {@code url} and has a write refused. */
    private static void assertReadsAndRefusesWrites(String url) {
        long s = open(url, true, null).num("session");
        assertTrue(H2.call(Ops.SESSION_INFO, s, 0, null).json().get("read_only").getAsBoolean());

        long cursor = H2.query(s, "select id from t").num("cursor");
        assertEquals(7L, Resp.of(Bridge.call(Ops.FETCH, cursor, 10, null))
                .batch().columns[0].i64[0]);
        Resp.of(Bridge.call(Ops.CLOSE_CURSOR, cursor, 0, null)).assertOk();

        JsonObject refused = H2.query(s, "insert into t values (8)").error();
        assertTrue(refused.get("message").getAsString().contains("readonly"), refused.toString());
        H2.close(s);
    }

    @Test
    void aReadOnlySessionReadsAndRefusesWrites() {
        assertReadsAndRefusesWrites("jdbc:sqlite:" + db);
    }

    @Test
    void urlParametersAreKept() {
        assertReadsAndRefusesWrites("jdbc:sqlite:" + db + "?foreign_keys=on&busy_timeout=100");
        assertReadsAndRefusesWrites("jdbc:sqlite:" + db.toUri() + "?mode=ro");
    }

    @Test
    void aDatabaseInWalModeIsRead() {
        long s = open("jdbc:sqlite:" + db, false, null).num("session");
        H2.exec(s, "pragma journal_mode=wal");
        assertReadsAndRefusesWrites("jdbc:sqlite:" + db);
        H2.close(s);
        // And with no writer left to have made the -wal and -shm files.
        assertReadsAndRefusesWrites("jdbc:sqlite:" + db);
    }

    @Test
    void aMissingFileIsAnErrorAndIsNotCreated() {
        Path missing = dir.resolve("missing.db");
        JsonObject error = open("jdbc:sqlite:" + missing, true, null).error();
        assertTrue(error.get("message").getAsString().contains("unable to open database file"),
                error.toString());
        assertFalse(Files.exists(missing), "a connection that only reads made a database");
    }

    @Test
    void aModeTheUserSetIsLeftAlone() {
        Properties chosen = new Properties();
        chosen.setProperty("open_mode", "6");
        Session.openSqliteReadOnly(DRIVER, chosen);
        assertEquals("6", chosen.getProperty("open_mode"));

        // Such a session is refused by the driver rather than opened writable.
        JsonObject props = new JsonObject();
        props.addProperty("open_mode", "6");
        assertFalse(open("jdbc:sqlite:" + db, true, props).ok);

        Properties other = new Properties();
        Session.openSqliteReadOnly(H2.DRIVER, other);
        assertTrue(other.isEmpty(), "no other driver is told about it");
    }
}
