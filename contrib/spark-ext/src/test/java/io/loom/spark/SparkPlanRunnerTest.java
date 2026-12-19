package io.loom.spark;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.substrait.proto.Plan;
import io.substrait.proto.PlanRel;
import io.substrait.proto.ReadRel;
import io.substrait.proto.Rel;
import io.substrait.proto.RelRoot;
import io.substrait.proto.SortRel;
import java.util.Arrays;
import java.util.List;
import org.apache.spark.api.java.JavaSparkContext;
import org.apache.spark.sql.Dataset;
import org.apache.spark.sql.Row;
import org.apache.spark.sql.RowFactory;
import org.apache.spark.sql.SparkSession;
import org.apache.spark.sql.functions;
import org.apache.spark.sql.types.DataTypes;
import org.apache.spark.sql.types.StructType;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

class SparkPlanRunnerTest {
    private static final String VIEW = "loom_input";
    private static SparkSession spark;

    private SparkPlanRunner runner;

    @BeforeAll
    static void startSpark() {
        spark = SparkSession.builder()
                .master("local[1]")
                .appName("loom-spark-plan-test")
                .config("spark.ui.enabled", "false")
                .config("spark.sql.shuffle.partitions", "1")
                .getOrCreate();
    }

    @AfterAll
    static void stopSpark() {
        if (spark != null) {
            spark.stop();
        }
    }

    @BeforeEach
    void createInput() {
        runner = new SparkPlanRunner(spark);
        input().createOrReplaceTempView(VIEW);
    }

    @Test
    void optimizedProjectFilterRoundTripMatchesSchemaRowsNullAndOrder() throws Exception {
        Dataset<Row> query = spark.table(VIEW)
                .filter(functions.col("id").geq(2))
                .select(
                        functions.col("id"),
                        functions.col("amount"),
                        functions.lit((Object) null).cast(DataTypes.IntegerType).as("missing"));

        SparkPlanRunner.Execution execution = runner.run(query, VIEW, RunLimits.defaults());

        Plan plan = Plan.parseFrom(execution.protobuf());
        assertEquals(ReadRel.ReadTypeCase.NAMED_TABLE, leaf(plan).getReadTypeCase());
        assertEquals(VIEW, leaf(plan).getNamedTable().getNames(0));
        assertTrue(execution.arrowIpc().length > 0);

        assertEquals(query.schema(), execution.sparkNative().schema());
        assertEquals(query.schema(), execution.loom().schema());
        List<Row> expected = query.collectAsList();
        assertEquals(expected, execution.sparkNative().collectAsList());
        assertEquals(expected, execution.loom().collectAsList());
        assertEquals(List.of(2, 3, 4), execution.loom().collectAsList().stream()
                .map(row -> row.getInt(0))
                .toList());
        assertTrue(execution.loom().collectAsList().stream()
                .allMatch(row -> row.isNullAt(2)));
    }

    @Test
    void readOnlyRoundTripPreservesRowsAndOrder() throws Exception {
        Dataset<Row> query = spark.table(VIEW);

        SparkPlanRunner.Execution execution = runner.run(query, VIEW, RunLimits.defaults());

        assertEquals(query.schema(), execution.sparkNative().schema());
        assertEquals(query.schema(), execution.loom().schema());
        assertEquals(query.collectAsList(), execution.sparkNative().collectAsList());
        assertEquals(query.collectAsList(), execution.loom().collectAsList());
        assertEquals(
                List.of(1, 2, 3, 4),
                execution.loom().collectAsList().stream().map(row -> row.getInt(0)).toList());
    }

    @Test
    void rejectsUnsupportedSparkRelations() {
        Dataset<Row> aggregate = spark.table(VIEW).groupBy("id").count();
        Dataset<Row> sort = spark.table(VIEW).sort("id");

        UnsupportedOperationException aggregateError = assertThrows(
                UnsupportedOperationException.class, () -> runner.toProtobuf(aggregate, VIEW));
        UnsupportedOperationException sortError = assertThrows(
                UnsupportedOperationException.class, () -> runner.toProtobuf(sort, VIEW));

        assertTrue(aggregateError.getMessage().contains("Aggregate"));
        assertTrue(sortError.getMessage().contains("Sort"));
    }

    @Test
    void rejectsLocalFilesBeforeResolvingAnyPath() throws Exception {
        Plan source = Plan.parseFrom(runner.toProtobuf(spark.table(VIEW), VIEW));
        ReadRel read = source.getRelations(0).getRoot().getInput().getRead();
        ReadRel localRead = read.toBuilder()
                .clearNamedTable()
                .setLocalFiles(ReadRel.LocalFiles.newBuilder()
                        .addItems(ReadRel.LocalFiles.FileOrFiles.newBuilder()
                                .setUriPath("/tmp/unauthorized-loom-input.parquet")
                                .setPartitionIndex(0)
                                .setStart(0)
                                .setLength(0)))
                .build();
        Plan localPlan = replaceRootInput(
                source, Rel.newBuilder().setRead(localRead).build());

        UnsupportedOperationException error = assertThrows(
                UnsupportedOperationException.class,
                () -> runner.toSparkDataset(localPlan.toByteArray()));
        assertTrue(error.getMessage().contains("LocalFiles"));
    }

    @Test
    void rejectsUnauthorizedNamesAndPaths() throws Exception {
        Plan source = Plan.parseFrom(runner.toProtobuf(spark.table(VIEW), VIEW));
        ReadRel read = source.getRelations(0).getRoot().getInput().getRead();
        ReadRel unauthorizedRead = read.toBuilder()
                .setNamedTable(read.getNamedTable().toBuilder()
                        .clearNames()
                        .addNames("/tmp/unauthorized-loom-input"))
                .build();
        Plan unauthorizedPlan = replaceRootInput(
                source, Rel.newBuilder().setRead(unauthorizedRead).build());

        IllegalArgumentException protobufError = assertThrows(
                IllegalArgumentException.class,
                () -> runner.toSparkDataset(unauthorizedPlan.toByteArray()));
        IllegalArgumentException sparkError = assertThrows(
                IllegalArgumentException.class,
                () -> runner.toProtobuf(spark.table(VIEW), "file:/tmp/unauthorized"));

        assertTrue(protobufError.getMessage().contains("Unauthorized NamedTable"));
        assertTrue(sparkError.getMessage().contains("Unauthorized NamedTable"));
    }

    @Test
    void rejectsUnsupportedSubstraitRelations() throws Exception {
        Plan source = Plan.parseFrom(runner.toProtobuf(spark.table(VIEW), VIEW));
        Rel input = source.getRelations(0).getRoot().getInput();
        Plan sortPlan = replaceRootInput(
                source,
                Rel.newBuilder()
                        .setSort(SortRel.newBuilder().setInput(input))
                        .build());

        UnsupportedOperationException error = assertThrows(
                UnsupportedOperationException.class,
                () -> runner.toSparkDataset(sortPlan.toByteArray()));
        assertTrue(error.getMessage().contains("SORT"));
        assertFalse(sortPlan.getRelations(0).getRoot().getInput().hasRead());
    }

    private static Dataset<Row> input() {
        StructType schema = DataTypes.createStructType(Arrays.asList(
                DataTypes.createStructField("id", DataTypes.IntegerType, false),
                DataTypes.createStructField("amount", DataTypes.DoubleType, false)));
        List<Row> rows = Arrays.asList(
                RowFactory.create(1, 10.5),
                RowFactory.create(2, 20.0),
                RowFactory.create(3, 30.25),
                RowFactory.create(4, 40.75));
        JavaSparkContext context = JavaSparkContext.fromSparkContext(spark.sparkContext());
        return spark.createDataFrame(context.parallelize(rows, 1), schema);
    }

    private static ReadRel leaf(Plan plan) {
        Rel current = plan.getRelations(0).getRoot().getInput();
        while (!current.hasRead()) {
            if (current.hasProject()) {
                current = current.getProject().getInput();
            } else if (current.hasFilter()) {
                current = current.getFilter().getInput();
            } else {
                throw new AssertionError("Unexpected relation " + current.getRelTypeCase());
            }
        }
        return current.getRead();
    }

    private static Plan replaceRootInput(Plan plan, Rel input) {
        PlanRel relation = plan.getRelations(0);
        RelRoot root = relation.getRoot();
        return plan.toBuilder()
                .setRelations(
                        0,
                        relation.toBuilder()
                                .setRoot(root.toBuilder().setInput(input))
                                .build())
                .build();
    }
}
