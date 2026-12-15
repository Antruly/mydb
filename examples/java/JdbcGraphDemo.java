import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.Savepoint;
import java.sql.Statement;
import java.sql.Types;
import java.util.Properties;
import java.util.UUID;

/** Property graph writes, queries and transactions over the MySQL protocol. */
public class JdbcGraphDemo {
    private static final String GRAPH = "social";
    private static final String ALICE = "Alice's 中文🔎";

    private static String env(String name, String fallback) {
        String value = System.getenv(name);
        return value == null ? fallback : value;
    }

    private static boolean flag(String name, boolean fallback) {
        String value = env(name, Boolean.toString(fallback));
        require(value.equals("true") || value.equals("false"), name + " must be true or false");
        return Boolean.parseBoolean(value);
    }

    private static void require(boolean condition, String message) {
        if (!condition) {
            throw new IllegalStateException(message);
        }
    }

    private static void execute(Connection connection, String sql) throws SQLException {
        try (Statement statement = connection.createStatement()) {
            statement.execute(sql);
        }
    }

    private static ResultSet executeRows(PreparedStatement statement) throws SQLException {
        // Connector/J's SQL classifier rejects executeQuery for GQL MATCH and INSERT RETURN.
        require(statement.execute(), "Expected a graph result set");
        return statement.getResultSet();
    }

    private static void requireTls(Connection connection) throws SQLException {
        try (Statement statement = connection.createStatement();
             ResultSet rows = statement.executeQuery("SHOW SESSION STATUS LIKE 'Ssl_cipher'")) {
            require(rows.next() && !rows.getString(2).isEmpty(), "TLS is required");
        }
    }

    private static void verifyPreparation(Connection connection, boolean serverPrepared) throws SQLException {
        String[] queries = {
            "MATCH (n:Person {id:?}) RETURN CAST(n.id AS INT64) AS id",
            "SELECT id FROM GRAPH_TABLE(" + GRAPH
                    + " MATCH (n:Person {id:?}) COLUMNS(CAST(n.id AS INT64) AS id)) AS g"
        };
        for (String sql : queries) {
            try (PreparedStatement query = connection.prepareStatement(sql)) {
                boolean actual = query.getClass().getName().endsWith(".ServerPreparedStatement");
                require(actual == serverPrepared, "Unexpected driver preparation mode: " + query.getClass().getName());
                query.setLong(1, 1L);
                try (ResultSet rows = executeRows(query)) {
                    require(!rows.next(), "New graph must be empty");
                }
            }
        }
        System.out.println("PASS preparation: GQL and GRAPH_TABLE use "
                + (serverPrepared ? "server" : "client") + " prepared statements");
    }

    private static void verifyCounts(Connection connection, long nodes, long edges) throws SQLException {
        String[] queries = {"MATCH (n:Person) RETURN COUNT(*) AS total",
                            "MATCH ()-[e:FOLLOWS]->() RETURN COUNT(*) AS total"};
        long[] expected = {nodes, edges};
        for (int i = 0; i < queries.length; i++) {
            try (PreparedStatement statement = connection.prepareStatement(queries[i]);
                 ResultSet rows = executeRows(statement)) {
                require(rows.next() && rows.getLong("total") == expected[i] && !rows.next(),
                        "Unexpected " + (i == 0 ? "node" : "edge") + " count; expected " + expected[i]);
            }
        }
    }

    private static void insertPerson(Connection connection, long id, String name, String note)
            throws SQLException {
        try (PreparedStatement insert = connection.prepareStatement(
                "INSERT (n:Person {id:?, name:?, note:?}) RETURN ELEMENT_ID(n) AS element_id")) {
            insert.setLong(1, id);
            insert.setString(2, name);
            if (note == null) {
                insert.setNull(3, Types.VARCHAR);
            } else {
                insert.setString(3, note);
            }
            try (ResultSet rows = executeRows(insert)) {
                require(rows.next() && !rows.getString("element_id").isEmpty() && !rows.next(),
                        "Node insertion must return one opaque element ID");
            }
        }
    }

    private static void insertEdge(Connection connection, long from, long to, double weight)
            throws SQLException {
        try (PreparedStatement insert = connection.prepareStatement(
                "MATCH (a:Person {id:?}), (b:Person {id:?}) "
                + "INSERT (a)-[e:FOLLOWS {weight:?}]->(b) RETURN ELEMENT_ID(e) AS element_id")) {
            insert.setLong(1, from);
            insert.setLong(2, to);
            insert.setDouble(3, weight);
            try (ResultSet rows = executeRows(insert)) {
                require(rows.next() && !rows.getString("element_id").isEmpty() && !rows.next(),
                        "Edge insertion must find both endpoints and return one element ID");
            }
        }
    }

    private static void verifyPerson(Connection connection, String expectedName) throws SQLException {
        try (PreparedStatement query = connection.prepareStatement(
                "MATCH (n:Person {id:?}) RETURN CAST(n.id AS INT64) AS id, "
                + "CAST(n.name AS STRING) AS name, CAST(n.note AS STRING) AS note")) {
            query.setLong(1, 1L);
            try (ResultSet rows = executeRows(query)) {
                require(rows.getMetaData().getColumnType(1) == Types.BIGINT, "INT64 metadata");
                require(rows.getMetaData().getColumnType(2) == Types.VARCHAR, "STRING metadata");
                require(rows.next() && rows.getLong("id") == 1 && expectedName.equals(rows.getString("name")),
                        "Node business key and Unicode/string parameter round trip");
                require(rows.getString("note") == null && rows.wasNull(), "Null property round trip");
                require(!rows.next(), "Unexpected duplicate person");
            }
        }
    }

    private static void verifyEdge(Connection connection, double expectedWeight) throws SQLException {
        try (PreparedStatement query = connection.prepareStatement(
                "MATCH (a:Person {id:?})-[e:FOLLOWS]->(b:Person) "
                + "RETURN CAST(b.id AS INT64) AS id, CAST(b.name AS STRING) AS name, "
                + "CAST(e.weight AS FLOAT64) AS weight")) {
            query.setLong(1, 1L);
            try (ResultSet rows = executeRows(query)) {
                require(rows.next() && rows.getLong("id") == 2 && "Bob".equals(rows.getString("name"))
                        && rows.getDouble("weight") == expectedWeight && !rows.next(), "One-hop edge and weight");
            }
        }
    }

    private static void verifyQueries(Connection connection) throws SQLException {
        verifyPerson(connection, ALICE);
        verifyEdge(connection, 1.5);
        String match = "MATCH p = TRAIL (a:Person {id:?})-[:FOLLOWS]->{1,2}(b:Person) ";
        String columns = "CAST(b.id AS INT64) AS id, CAST(b.name AS STRING) AS name, PATH_LENGTH(p) AS hops";
        String[] queries = {
            match + "RETURN " + columns + " ORDER BY hops, id",
            "SELECT g.id,g.name,g.hops FROM GRAPH_TABLE(" + GRAPH + " "
                    + match + "COLUMNS(" + columns + ")) AS g ORDER BY g.hops,g.id"
        };
        for (String sql : queries) {
            try (PreparedStatement query = connection.prepareStatement(sql)) {
                query.setLong(1, 1L);
                try (ResultSet rows = sql.startsWith("SELECT") ? query.executeQuery() : executeRows(query)) {
                    for (int hop = 1; hop <= 2; hop++) {
                        String name = hop == 1 ? "Bob" : "Carol";
                        require(rows.next() && rows.getLong("id") == hop + 1
                                && name.equals(rows.getString("name")) && rows.getLong("hops") == hop,
                                "Unexpected traversal result at hop " + hop);
                        System.out.println((sql.startsWith("SELECT") ? "SQL" : "GQL")
                                + ": " + name + ", hops=" + hop);
                    }
                    require(!rows.next(), "Unexpected traversal row");
                }
            }
        }
        System.out.println("PASS queries: typed metadata, Unicode, NULL, edges, bounded GQL and GRAPH_TABLE");
    }

    private static void demoTransactions(Connection writer, Connection observer) throws SQLException {
        writer.setTransactionIsolation(Connection.TRANSACTION_READ_COMMITTED);
        observer.setTransactionIsolation(Connection.TRANSACTION_READ_COMMITTED);
        writer.setAutoCommit(false);
        try {
            insertPerson(writer, 1, ALICE, null);
            insertPerson(writer, 2, "Bob", "reader");
            insertPerson(writer, 3, "Carol", "author");
            insertEdge(writer, 1, 2, 1.5);
            insertEdge(writer, 2, 3, 2.25);
            verifyCounts(writer, 3, 2);
            verifyCounts(observer, 0, 0);

            Savepoint saved = writer.setSavepoint("before_temporary_person");
            insertPerson(writer, 4, "Temporary", null);
            insertEdge(writer, 3, 4, 9.0);
            verifyCounts(writer, 4, 3);
            writer.rollback(saved);
            writer.releaseSavepoint(saved);
            verifyCounts(writer, 3, 2);
            writer.commit();
            verifyCounts(observer, 3, 2);
            verifyPerson(observer, ALICE);
            System.out.println("PASS commit and savepoint: 3 nodes, 2 edges; uncommitted data is private");

            insertPerson(writer, 4, "Rolled back", null);
            insertEdge(writer, 3, 4, 9.0);
            execute(writer, "MATCH (n:Person {id:1}) SET n.name='temporary'");
            execute(writer, "MATCH (:Person {id:1})-[e:FOLLOWS]->() SET e.weight=99.0");
            verifyCounts(writer, 4, 3);
            verifyPerson(writer, "temporary");
            verifyEdge(writer, 99.0);
            verifyCounts(observer, 3, 2);
            verifyPerson(observer, ALICE);
            verifyEdge(observer, 1.5);
            writer.rollback();
            verifyCounts(writer, 3, 2);
            verifyCounts(observer, 3, 2);
        } finally {
            // Roll back before restoring autocommit, which would otherwise commit pending work.
            writer.rollback();
            writer.setAutoCommit(true);
        }
        verifyQueries(writer);
        verifyQueries(observer);
        System.out.println("PASS rollback: new nodes/edges and property updates were undone");
    }

    private static final class DemoDatabase implements AutoCloseable {
        private final Connection connection;
        private final String schema;
        private boolean keep;

        DemoDatabase(Connection connection, String schema) {
            this.connection = connection;
            this.schema = schema;
        }

        @Override
        public void close() throws SQLException {
            if (!connection.getAutoCommit()) {
                connection.rollback();
                connection.setAutoCommit(true);
            }
            if (keep) {
                System.out.println("Kept database=" + schema + ", graph=" + GRAPH);
            } else {
                // Graphs must be dropped explicitly before their containing database.
                connection.setCatalog(schema);
                execute(connection, "SESSION RESET GRAPH");
                execute(connection, "DROP GRAPH IF EXISTS " + GRAPH);
                execute(connection, "DROP DATABASE " + schema);
                System.out.println("PASS cleanup: dropped " + schema);
            }
        }
    }

    public static void main(String[] args) throws Exception {
        require(args.length == 0, "Configure with WB_* environment variables; see examples/README.md");
        boolean serverPrepared = flag("WB_JDBC_SERVER_PREPARED", true);
        boolean keepData = flag("WB_GRAPH_KEEP_DATA", false);
        String url = env("WB_JDBC_URL", "jdbc:mysql://" + env("WB_HOST", "127.0.0.1") + ":"
                + env("WB_PORT", "8738") + "/" + env("WB_DB", "test"));
        Properties properties = new Properties();
        properties.setProperty("user", env("WB_USER", "root"));
        properties.setProperty("password", env("WB_PASSWORD", "root"));
        properties.setProperty("connectTimeout", "5000");
        properties.setProperty("socketTimeout", "15000");
        properties.setProperty("characterEncoding", "UTF-8");
        properties.setProperty("connectionTimeZone", "UTC");
        properties.setProperty("sslMode", "REQUIRED");
        properties.setProperty("useServerPrepStmts", Boolean.toString(serverPrepared));
        properties.setProperty("emulateUnsupportedPstmts", "false");
        Class.forName("com.mysql.cj.jdbc.Driver");

        String schema = "jdbc_graph_demo_" + UUID.randomUUID().toString().replace("-", "");
        try (Connection connection = DriverManager.getConnection(url, properties)) {
            requireTls(connection);
            System.out.println("Driver: " + connection.getMetaData().getDriverName() + " "
                    + connection.getMetaData().getDriverVersion());
            // Disable only this connection's binlog before graph DDL or a transaction.
            execute(connection, "SET SESSION sql_log_bin=0");
            execute(connection, "CREATE DATABASE " + schema);
            try (DemoDatabase database = new DemoDatabase(connection, schema)) {
                connection.setCatalog(schema);
                System.out.println("Using isolated schema " + schema + ", graph=" + GRAPH
                        + ", useServerPrepStmts=" + serverPrepared);
                execute(connection, "CREATE GRAPH " + GRAPH + " ANY PROPERTY GRAPH");
                execute(connection, "CREATE UNIQUE GRAPH INDEX person_id ON " + GRAPH
                        + " NODE LABEL Person (id INT64)");
                execute(connection, "SESSION SET GRAPH " + GRAPH);
                verifyPreparation(connection, serverPrepared);
                try (Connection observer = DriverManager.getConnection(url, properties)) {
                    requireTls(observer);
                    observer.setCatalog(schema);
                    execute(observer, "SESSION SET GRAPH " + GRAPH);
                    demoTransactions(connection, observer);
                }
                // Only a successful run may opt out of cleanup.
                database.keep = keepData;
            }
        }
        System.out.println("PASS all JDBC graph examples");
    }
}
