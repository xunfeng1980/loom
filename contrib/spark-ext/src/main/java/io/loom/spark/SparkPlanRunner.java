package io.loom.spark;

import io.substrait.plan.PlanProtoConverter;
import io.substrait.plan.ProtoPlanConverter;
import com.google.protobuf.Descriptors;
import com.google.protobuf.Message;
import io.substrait.proto.AggregateFunction;
import io.substrait.proto.AggregateRel;
import io.substrait.proto.Expression;
import io.substrait.proto.FilterRel;
import io.substrait.proto.Plan;
import io.substrait.proto.PlanRel;
import io.substrait.proto.ProjectRel;
import io.substrait.proto.ReadRel;
import io.substrait.proto.Rel;
import io.substrait.proto.RelCommon;
import io.substrait.proto.SimpleExtensionDeclaration;
import io.substrait.proto.SimpleExtensionURN;
import io.substrait.proto.RelRoot;
import io.substrait.proto.SortRel;
import io.substrait.proto.Type;
import io.substrait.proto.Version;
import io.substrait.spark.logical.ToLogicalPlan;
import io.substrait.spark.logical.ToSubstraitRel;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.UncheckedIOException;
import java.net.URI;
import java.net.URISyntaxException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.file.Files;
import java.nio.file.LinkOption;
import java.nio.file.Path;
import java.nio.file.attribute.BasicFileAttributes;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.HexFormat;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Optional;
import java.util.regex.Pattern;
import org.apache.arrow.memory.BufferAllocator;
import org.apache.arrow.memory.RootAllocator;
import org.apache.arrow.vector.FieldVector;
import org.apache.arrow.vector.VectorSchemaRoot;
import org.apache.arrow.vector.ipc.ArrowStreamReader;
import org.apache.arrow.vector.types.Types;
import org.apache.arrow.vector.types.pojo.Field;
import org.apache.arrow.vector.util.Text;
import org.apache.spark.sql.AnalysisException;
import org.apache.spark.sql.Dataset;
import org.apache.spark.sql.Row;
import org.apache.spark.sql.RowFactory;
import org.apache.spark.sql.SparkSession;
import org.apache.spark.sql.catalyst.plans.logical.Aggregate;
import org.apache.spark.sql.catalyst.plans.logical.Filter;
import org.apache.spark.sql.catalyst.plans.logical.LocalRelation;
import org.apache.spark.sql.catalyst.plans.logical.LogicalPlan;
import org.apache.spark.sql.catalyst.plans.logical.Project;
import org.apache.spark.sql.catalyst.plans.logical.Sort;
import org.apache.spark.sql.execution.LogicalRDD;
import org.apache.spark.sql.types.DataType;
import org.apache.spark.sql.types.DataTypes;
import org.apache.spark.sql.types.StructField;
import org.apache.spark.sql.types.StructType;
import org.bouncycastle.crypto.digests.Blake3Digest;

public final class SparkPlanRunner {
    public enum Provider {
        LOOM_JIT,
        SPARK_NATIVE
    }

    private static final Pattern TEMP_VIEW_NAME = Pattern.compile("[A-Za-z_][A-Za-z0-9_]*");
    private static final Pattern BLAKE3_HEX = Pattern.compile("[0-9a-f]{64}");

    private final SparkSession spark;

    public SparkPlanRunner(SparkSession spark) {
        this.spark = Objects.requireNonNull(spark, "spark");
    }

    private static final class UnsupportedConversion extends UnsupportedOperationException {
        UnsupportedConversion(String message) {
            super(message);
        }
    }

    private static boolean mayDelegate(NativeProgram.Backend backend, RunLimits limits) {
        return backend == NativeProgram.Backend.AUTO && limits.equals(RunLimits.DEFAULT);
    }

    private static boolean unsupportedPlan(LoomException failure) {
        return failure.stage().equals("preflight")
                && failure.code().equals("unsupported")
                && failure.supportComponent() != SupportComponent.NONE;
    }

    public byte[] toProtobuf(Dataset<Row> query, String namedTable) {
        Objects.requireNonNull(query, "query");
        requireAuthorizedTempView(namedTable);
        LogicalPlan optimized = schemaOnlyPlan(query.queryExecution().optimizedPlan());

        Plan converted = normalizeFunctionAnchors(
                new PlanProtoConverter().toProto(new ToSubstraitRel().convert(optimized)));
        Plan.Builder rebound = converted.toBuilder()
                .setVersion(Version.newBuilder()
                        .setMinorNumber(110)
                        .setProducer("substrait-l2core/1"));
        PlanRel root = converted.getRelations(0);
        RelRoot relRoot = root.getRoot();
        Rel input = rebindLocalRead(relRoot.getInput(), namedTable);
        rebound.setRelations(
                0,
                root.toBuilder().setRoot(relRoot.toBuilder().setInput(input)).build());
        byte[] protobuf = rebound.build().toByteArray();
        validatePlan(protobuf);
        return protobuf;
    }

    public Dataset<Row> toSparkDataset(byte[] protobuf) {
        ValidatedPlan validated = validatePlan(protobuf);
        if (validated.read().hasLocalFiles()) {
            throw new UnsupportedOperationException(
                    "LocalFiles are not converted through Spark; use authorized Loom execution");
        }
        requireAuthorizedTempView(validated.tableName());
        LogicalPlan logical = new ToLogicalPlan(spark)
                .convert(new ProtoPlanConverter().from(sparkConversionPlan(validated.plan())));
        if (!(spark instanceof org.apache.spark.sql.classic.SparkSession classic)) {
            throw new UnsupportedOperationException("Spark 4 classic SparkSession is required");
        }
        return org.apache.spark.sql.classic.Dataset.ofRows(classic, logical);
    }

    public Dataset<Row> runLoom(byte[] protobuf, RunLimits limits) {
        return runLoom(protobuf, limits, NativeProgram.Backend.AUTO);
    }

    public Dataset<Row> runLoom(
            byte[] protobuf, RunLimits limits, NativeProgram.Backend backend) {
        Objects.requireNonNull(limits, "limits");
        NativeProgram.requireExecutableBackend(backend);
        ValidatedPlan validated = validatePlan(protobuf);
        String tableName = requireNamedTable(validated);
        requireAuthorizedTempView(tableName);
        NativeProgram program;
        try {
            program = planLoom(protobuf, Optional.of(tableName), backend);
        } catch (LoomException failure) {
            if (mayDelegate(backend, limits) && unsupportedPlan(failure)) {
                return toSparkDataset(protobuf);
            }
            throw failure;
        }
        byte[] arrowIpc;
        try (program) {
            byte[] input = packNamedTableInput(validated.read(), tableName, limits.maxInputBytes());
            arrowIpc = program.run(
                    Optional.of(tableName), input, limits, NativeProgram.Backend.JIT);
        }
        return fromArrowIpc(arrowIpc);
    }

    public Dataset<Row> runLoom(
            byte[] protobuf, RunLimits limits, LocalFilePolicy policy) {
        return runLoom(protobuf, limits, policy, NativeProgram.Backend.AUTO);
    }

    public Dataset<Row> runLoom(
            byte[] protobuf,
            RunLimits limits,
            LocalFilePolicy policy,
            NativeProgram.Backend backend) {
        Objects.requireNonNull(limits, "limits");
        Objects.requireNonNull(policy, "policy");
        NativeProgram.requireExecutableBackend(backend);
        ValidatedPlan validated = validatePlan(protobuf);
        if (!validated.read().hasLocalFiles()) {
            throw new IllegalArgumentException("LocalFilePolicy requires a LocalFiles plan");
        }
        ReadRel.LocalFiles.FileOrFiles file = validated.read().getLocalFiles().getItems(0);
        if (!policy.uri().equals(file.getUriFile())) {
            throw new IllegalArgumentException("LocalFiles URI is not authorized by LocalFilePolicy");
        }
        Plan anonymous = replaceRootRead(
                        validated.plan(),
                        validated.read().toBuilder()
                                .setExtensionTable(ReadRel.ExtensionTable.newBuilder()
                                        .setDetail(file.getExtension()))
                                .build())
                .toBuilder()
                .addExpectedTypeUrls(file.getExtension().getTypeUrl())
                .build();
        byte[] anonymousProtobuf = anonymous.toByteArray();
        byte[] arrowIpc;
        try (NativeProgram program = planLoom(anonymousProtobuf, Optional.empty(), backend)) {
            byte[] input = readAuthorizedFile(policy, limits);
            arrowIpc = program.run(Optional.empty(), input, limits, NativeProgram.Backend.JIT);
        }
        return fromArrowIpc(arrowIpc);
    }

    public NativeArrowBatch runLoomCData(
            byte[] protobuf, RunLimits limits, BufferAllocator allocator) {
        Objects.requireNonNull(limits, "limits");
        Objects.requireNonNull(allocator, "allocator");
        ValidatedPlan validated = validatePlan(protobuf);
        String tableName = requireNamedTable(validated);
        requireAuthorizedTempView(tableName);
        try (NativeProgram program =
                planLoom(protobuf, Optional.of(tableName), NativeProgram.Backend.AUTO)) {
            byte[] input = packNamedTableInput(validated.read(), tableName, limits.maxInputBytes());
            return program.runCArray(
                    Optional.of(tableName), input, limits, allocator, NativeProgram.Backend.JIT);
        }
    }

    public StreamResult runLoomStream(
            byte[] protobuf, RunLimits limits, NativeStream.Options options) {
        return runLoomStream(protobuf, limits, options, NativeProgram.Backend.AUTO);
    }

    public StreamResult runLoomStream(
            byte[] protobuf,
            RunLimits limits,
            NativeStream.Options options,
            NativeProgram.Backend backend) {
        Objects.requireNonNull(limits, "limits");
        Objects.requireNonNull(options, "options");
        NativeProgram.requireExecutableBackend(backend);
        ValidatedPlan validated = validatePlan(protobuf);
        String tableName = requireNamedTable(validated);
        requireAuthorizedTempView(tableName);
        List<NativeStream.Event> events = new ArrayList<>();
        try (NativeProgram program = planLoom(protobuf, Optional.of(tableName), backend);
                NativeStream stream = NativeStream.open(
                        program,
                        Optional.of(tableName),
                        limits,
                        options,
                        NativeProgram.Backend.JIT)) {
            byte[] input = packNamedTableInput(
                    validated.read(), tableName, Math.min(limits.maxInputBytes(), options.maxInputBytes()));
            events.addAll(stream.push(input));
            events.addAll(stream.finish());
        }

        List<StreamWindow> windows = new ArrayList<>();
        Long windowCount = null;
        Long sourceRows = null;
        for (NativeStream.Event event : events) {
            if (event.kind() == NativeStream.EventKind.WINDOW) {
                windows.add(new StreamWindow(
                        event.windowId(),
                        event.first(),
                        event.last(),
                        event.backend(),
                        event.arrowIpc(),
                        fromArrowIpc(event.arrowIpc())));
            } else {
                if (windowCount != null) {
                    throw new LoomException("stream", "event", "stream returned multiple END events");
                }
                windowCount = event.windowCount();
                sourceRows = event.sourceRows();
            }
        }
        if (windowCount == null || sourceRows == null || windowCount != windows.size()) {
            throw new LoomException("stream", "event", "stream returned inconsistent END metadata");
        }
        return new StreamResult(windows, windowCount, sourceRows);
    }

    public Execution run(Dataset<Row> query, String namedTable, RunLimits limits) {
        return run(query, namedTable, limits, NativeProgram.Backend.AUTO);
    }

    public Execution run(
            Dataset<Row> query,
            String namedTable,
            RunLimits limits,
            NativeProgram.Backend backend) {
        Objects.requireNonNull(query, "query");
        Objects.requireNonNull(limits, "limits");
        NativeProgram.requireExecutableBackend(backend);
        requireAuthorizedTempView(namedTable);

        byte[] protobuf;
        try {
            protobuf = toProtobuf(query, namedTable);
        } catch (UnsupportedConversion failure) {
            if (mayDelegate(backend, limits)) {
                return sparkNative(query, null, failure, SupportComponent.NORMALIZER);
            }
            throw failure;
        }

        NativeProgram program;
        try {
            program = planLoom(protobuf, Optional.of(namedTable), backend);
        } catch (LoomException failure) {
            if (mayDelegate(backend, limits) && unsupportedPlan(failure)) {
                return sparkNative(query, protobuf, failure, failure.supportComponent());
            }
            throw failure;
        }
        try (program) {
            ValidatedPlan validated = validatePlan(protobuf);
            byte[] input = packNamedTableInput(validated.read(), namedTable, limits.maxInputBytes());
            byte[] arrowIpc = program.run(
                    Optional.of(namedTable), input, limits, NativeProgram.Backend.JIT);
            Dataset<Row> loom = fromArrowIpc(arrowIpc);
            return new Execution(
                    protobuf,
                    arrowIpc,
                    loom,
                    query,
                    Provider.LOOM_JIT,
                    null,
                    SupportComponent.NONE);
        }
    }

    public Dataset<Row> fromArrowIpc(byte[] arrowIpc) {
        Objects.requireNonNull(arrowIpc, "arrowIpc");
        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE);
                ArrowStreamReader reader =
                        new ArrowStreamReader(new ByteArrayInputStream(arrowIpc), allocator)) {
            VectorSchemaRoot root = reader.getVectorSchemaRoot();
            List<Row> rows = new ArrayList<>();
            while (reader.loadNextBatch()) {
                appendRows(root, rows);
            }
            return spark.createDataFrame(rows, toSparkSchema(root));
        } catch (IOException e) {
            throw new UncheckedIOException("Cannot decode Loom Arrow IPC output", e);
        }
    }

    public Dataset<Row> fromArrowCData(NativeArrowBatch batch) {
        Objects.requireNonNull(batch, "batch");
        VectorSchemaRoot root = batch.root();
        List<Row> rows = new ArrayList<>(root.getRowCount());
        appendRows(root, rows);
        return spark.createDataFrame(rows, toSparkSchema(root));
    }

    private static void appendRows(VectorSchemaRoot root, List<Row> rows) {
        List<FieldVector> vectors = root.getFieldVectors();
        int rowCount = root.getRowCount();
        for (int rowIndex = 0; rowIndex < rowCount; rowIndex++) {
            Object[] values = new Object[vectors.size()];
            for (int column = 0; column < vectors.size(); column++) {
                Object value = vectors.get(column).getObject(rowIndex);
                values[column] = value instanceof Text text ? text.toString() : value;
            }
            rows.add(RowFactory.create(values));
        }
    }

    private static StructType toSparkSchema(VectorSchemaRoot root) {
        return toSparkSchema(root.getSchema().getFields(), root.getFieldVectors());
    }

    private static NativeProgram planLoom(
            byte[] protobuf, Optional<String> tableName, NativeProgram.Backend backend) {
        NativeProgram program = NativeProgram.load(protobuf);
        try {
            program.preflight(tableName, backend);
            return program;
        } catch (RuntimeException | Error failure) {
            program.close();
            throw failure;
        }
    }

    private static Execution sparkNative(
            Dataset<Row> query,
            byte[] protobuf,
            RuntimeException failure,
            SupportComponent fallbackComponent) {
        String reason = failure.getMessage() == null
                ? failure.getClass().getSimpleName()
                : failure.getMessage();
        return new Execution(
                protobuf, null, null, query, Provider.SPARK_NATIVE, reason, fallbackComponent);
    }

    private byte[] packNamedTableInput(ReadRel read, String tableName, long maxInputBytes) {
        List<String> names = read.getBaseSchema().getNamesList();
        if (names.isEmpty()) {
            throw new UnsupportedOperationException("NamedTable input schema must not be empty");
        }
        Dataset<Row> table = spark.table(tableName);
        Dataset<Row> input = table.select(
                names.get(0), names.subList(1, names.size()).toArray(String[]::new));
        StructType schema = input.schema();
        StructField[] fields = schema.fields();
        int rowWidth = 0;
        for (int index = 0; index < fields.length; index++) {
            StructField field = fields[index];
            Type type = read.getBaseSchema().getStruct().getTypes(index);
            int width = requiredWireWidth(field, type);
            rowWidth = Math.addExact(rowWidth, width);
        }

        // Ask Spark for at most one overflow row. Reserve space for the array
        // header and keep the sentinel representable even for one-byte rows.
        long capacity = Math.min(maxInputBytes, Integer.MAX_VALUE - 8L);
        int maxRows = (int) (capacity / rowWidth);
        List<Row> rows = input.takeAsList(maxRows + 1);
        if (rows.size() > maxRows) {
            throw new IllegalArgumentException(capacity == maxInputBytes
                    ? "NamedTable input exceeds maxInputBytes"
                    : "NamedTable input exceeds the Java buffer limit");
        }
        int byteCount = Math.multiplyExact(rows.size(), rowWidth);
        ByteBuffer buffer = ByteBuffer.allocate(byteCount).order(ByteOrder.LITTLE_ENDIAN);
        for (Row row : rows) {
            for (int column = 0; column < fields.length; column++) {
                Object value = row.get(column);
                if (value == null) {
                    throw new UnsupportedOperationException(
                            "NamedTable direct input does not support NULL values");
                }
                DataType dataType = fields[column].dataType();
                if (dataType.equals(DataTypes.BooleanType)) {
                    buffer.put((byte) ((Boolean) value ? 1 : 0));
                } else if (dataType.equals(DataTypes.IntegerType)) {
                    buffer.putInt((Integer) value);
                } else if (dataType.equals(DataTypes.LongType)) {
                    buffer.putLong((Long) value);
                } else if (dataType.equals(DataTypes.FloatType)) {
                    buffer.putFloat((Float) value);
                } else if (dataType.equals(DataTypes.DoubleType)) {
                    buffer.putDouble((Double) value);
                }
            }
        }
        return buffer.array();
    }

    private static int requiredWireWidth(StructField field, Type type) {
        DataType dataType = field.dataType();
        boolean required = !field.nullable()
                && switch (type.getKindCase()) {
                    case BOOL -> type.getBool().getNullability() == Type.Nullability.NULLABILITY_REQUIRED;
                    case I32 -> type.getI32().getNullability() == Type.Nullability.NULLABILITY_REQUIRED;
                    case I64 -> type.getI64().getNullability() == Type.Nullability.NULLABILITY_REQUIRED;
                    case FP32 -> type.getFp32().getNullability() == Type.Nullability.NULLABILITY_REQUIRED;
                    case FP64 -> type.getFp64().getNullability() == Type.Nullability.NULLABILITY_REQUIRED;
                    default -> false;
                };
        if (!required) {
            throw new UnsupportedOperationException(
                    "NamedTable direct input requires non-nullable Bool/I32/I64/Fp32/Fp64 fields: "
                            + field.name());
        }
        if (dataType.equals(DataTypes.BooleanType) && type.getKindCase() == Type.KindCase.BOOL) {
            return 1;
        }
        if (dataType.equals(DataTypes.IntegerType) && type.getKindCase() == Type.KindCase.I32) {
            return 4;
        }
        if (dataType.equals(DataTypes.LongType) && type.getKindCase() == Type.KindCase.I64) {
            return 8;
        }
        if (dataType.equals(DataTypes.FloatType) && type.getKindCase() == Type.KindCase.FP32) {
            return 4;
        }
        if (dataType.equals(DataTypes.DoubleType) && type.getKindCase() == Type.KindCase.FP64) {
            return 8;
        }
        throw new UnsupportedOperationException(
                "Spark and Substrait NamedTable schemas differ at field " + field.name());
    }

    private static StructType toSparkSchema(List<Field> fields, List<FieldVector> vectors) {
        StructField[] sparkFields = new StructField[fields.size()];
        for (int index = 0; index < fields.size(); index++) {
            Field field = fields.get(index);
            Types.MinorType minorType = vectors.get(index).getMinorType();
            DataType dataType =
                    switch (minorType) {
                        case BIT -> DataTypes.BooleanType;
                        case INT -> DataTypes.IntegerType;
                        case BIGINT -> DataTypes.LongType;
                        case FLOAT4 -> DataTypes.FloatType;
                        case FLOAT8 -> DataTypes.DoubleType;
                        case VARCHAR -> DataTypes.StringType;
                        default -> throw new UnsupportedOperationException(
                                "Unsupported Arrow result type " + minorType + " for " + field.getName());
                    };
            sparkFields[index] = DataTypes.createStructField(
                    field.getName(), dataType, field.isNullable());
        }
        return DataTypes.createStructType(Arrays.asList(sparkFields));
    }

    private static Plan normalizeFunctionAnchors(Plan plan) {
        Map<Integer, Integer> urnAnchors = new HashMap<>();
        Map<Integer, Integer> functionAnchors = new HashMap<>();
        Plan.Builder normalized = plan.toBuilder().clearExtensionUrns().clearExtensions();
        for (int index = 0; index < plan.getExtensionUrnsCount(); index++) {
            SimpleExtensionURN urn = plan.getExtensionUrns(index);
            urnAnchors.put(urn.getExtensionUrnAnchor(), index);
            normalized.addExtensionUrns(urn.toBuilder().setExtensionUrnAnchor(index));
        }
        for (int index = 0; index < plan.getExtensionsCount(); index++) {
            SimpleExtensionDeclaration declaration = plan.getExtensions(index);
            if (declaration.hasExtensionFunction()) {
                SimpleExtensionDeclaration.ExtensionFunction function = declaration.getExtensionFunction();
                functionAnchors.put(function.getFunctionAnchor(), index);
                Integer urnAnchor = urnAnchors.get(function.getExtensionUrnReference());
                if (urnAnchor == null) {
                    throw new UnsupportedOperationException(
                            "Unknown Substrait extension URN anchor " + function.getExtensionUrnReference());
                }
                normalized.addExtensions(declaration.toBuilder()
                        .setExtensionFunction(function.toBuilder()
                                .setFunctionAnchor(index)
                                .setExtensionUrnReference(urnAnchor)));
            } else {
                normalized.addExtensions(declaration);
            }
        }
        return (Plan) renumberFunctionReferences(normalized.build(), functionAnchors);
    }

    private static Message renumberFunctionReferences(
            Message message, Map<Integer, Integer> functionAnchors) {
        Message.Builder builder = message.toBuilder();
        for (Map.Entry<Descriptors.FieldDescriptor, Object> entry : message.getAllFields().entrySet()) {
            Descriptors.FieldDescriptor field = entry.getKey();
            Object value = entry.getValue();
            if (field.getJavaType() == Descriptors.FieldDescriptor.JavaType.MESSAGE) {
                if (field.isRepeated()) {
                    List<Message> nested = new ArrayList<>();
                    for (Object item : (List<?>) value) {
                        nested.add(renumberFunctionReferences((Message) item, functionAnchors));
                    }
                    builder.setField(field, nested);
                } else {
                    builder.setField(
                            field, renumberFunctionReferences((Message) value, functionAnchors));
                }
            } else if ((message instanceof Expression.ScalarFunction
                            || message instanceof AggregateFunction)
                    && field.getName().equals("function_reference")) {
                Integer functionAnchor = functionAnchors.get(value);
                if (functionAnchor == null) {
                    throw new UnsupportedOperationException(
                            "Unknown Substrait function anchor " + value);
                }
                builder.setField(field, functionAnchor);
            }
        }
        return builder.build();
    }

    private static LogicalPlan schemaOnlyPlan(LogicalPlan plan) {
        if (plan instanceof LocalRelation || plan instanceof LogicalRDD) {
            // ToSubstraitRel normally counts and samples the RDD, or embeds
            // every local row. Rebinding needs only the original attributes.
            return new LocalRelation(
                    plan.output(), LocalRelation.apply$default$2(), false, scala.Option.empty());
        }
        if (plan instanceof Project || plan instanceof Filter || plan instanceof Aggregate || plan instanceof Sort) {
            return plan.mapChildren(SparkPlanRunner::schemaOnlyPlan);
        }
        throw new UnsupportedConversion(
                "Unsupported Spark relation: " + plan.getClass().getSimpleName());
    }

    private static boolean isIdentityProjection(ProjectRel project) {
        AggregateRel aggregate = project.getInput().getAggregate();
        int width = aggregate.getGroupingExpressionsCount() + aggregate.getMeasuresCount();
        if (project.getExpressionsCount() != width
                || !project.getCommon().hasEmit()
                || project.getCommon().getEmit().getOutputMappingCount() != width) {
            return false;
        }
        for (int index = 0; index < width; index++) {
            Expression.FieldReference selection = project.getExpressions(index).getSelection();
            if (!selection.hasDirectReference()
                    || !selection.hasRootReference()
                    || !selection.getDirectReference().hasStructField()
                    || selection.getDirectReference().getStructField().hasChild()
                    || selection.getDirectReference().getStructField().getField() != index
                    || project.getCommon().getEmit().getOutputMapping(index) != width + index) {
                return false;
            }
        }
        return true;
    }

    private static Rel rebindLocalRead(Rel rel, String namedTable) {
        if (rel.hasRead()) {
            ReadRel read = rel.getRead();
            if (!read.hasVirtualTable()) {
                throw new UnsupportedConversion(
                        "Unsupported Spark read conversion: " + read.getReadTypeCase());
            }
            ReadRel.NamedTable table = ReadRel.NamedTable.newBuilder()
                    .addNames(namedTable)
                    .build();
            return rel.toBuilder()
                    .setRead(read.toBuilder()
                            .clearCommon()
                            .clearVirtualTable()
                            .setNamedTable(table))
                    .build();
        }
        if (rel.hasProject()) {
            ProjectRel project = rel.getProject();
            if (project.getInput().hasAggregate() && isIdentityProjection(project)) {
                return rebindLocalRead(project.getInput(), namedTable);
            }
            return rel.toBuilder()
                    .setProject(project.toBuilder()
                            .setCommon(project.getCommon().toBuilder().clearHint())
                            .setInput(rebindLocalRead(project.getInput(), namedTable)))
                    .build();
        }
        if (rel.hasFilter()) {
            FilterRel filter = rel.getFilter();
            return rel.toBuilder()
                    .setFilter(filter.toBuilder()
                            .clearCommon()
                            .setInput(rebindLocalRead(filter.getInput(), namedTable)))
                    .build();
        }
        if (rel.hasAggregate()) {
            AggregateRel aggregate = rel.getAggregate();
            int groupingCount = aggregate.getGroupingExpressionsCount();
            int outputWidth = groupingCount + aggregate.getMeasuresCount();
            RelCommon.Emit.Builder emit = RelCommon.Emit.newBuilder();
            for (int index = 0; index < outputWidth; index++) {
                emit.addOutputMapping(index);
            }
            AggregateRel.Builder normalized = aggregate.toBuilder()
                    .clearCommon()
                    .clearAdvancedExtension()
                    .clearGroupings()
                    .setCommon(RelCommon.newBuilder().setEmit(emit))
                    .setInput(rebindLocalRead(aggregate.getInput(), namedTable));
            if (groupingCount > 0) {
                AggregateRel.Grouping.Builder grouping = AggregateRel.Grouping.newBuilder();
                for (int index = 0; index < groupingCount; index++) {
                    grouping.addExpressionReferences(index);
                }
                normalized.addGroupings(grouping);
            }
            normalized.clearMeasures();
            for (AggregateRel.Measure measure : aggregate.getMeasuresList()) {
                normalized.addMeasures(measure.toBuilder()
                        .setMeasure(measure.getMeasure().toBuilder().clearInvocation()));
            }
            return rel.toBuilder().setAggregate(normalized).build();
        }
        if (rel.hasSort()) {
            SortRel sort = rel.getSort();
            return rel.toBuilder()
                    .setSort(sort.toBuilder()
                            .clearCommon()
                            .clearAdvancedExtension()
                            .setInput(rebindLocalRead(sort.getInput(), namedTable)))
                    .build();
        }
        throw new UnsupportedConversion(
                "Unsupported Substrait relation from Spark: " + rel.getRelTypeCase());
    }

    private static Plan sparkConversionPlan(Plan plan) {
        PlanRel relation = plan.getRelations(0);
        RelRoot root = relation.getRoot();
        return plan.toBuilder()
                .setRelations(
                        0,
                        relation.toBuilder()
                                .setRoot(root.toBuilder()
                                        .setInput(sparkConversionRelation(root.getInput())))
                                .build())
                .build();
    }

    private static Rel sparkConversionRelation(Rel rel) {
        if (rel.hasProject()) {
            return rel.toBuilder()
                    .setProject(rel.getProject().toBuilder()
                            .setInput(sparkConversionRelation(rel.getProject().getInput())))
                    .build();
        }
        if (rel.hasFilter()) {
            return rel.toBuilder()
                    .setFilter(rel.getFilter().toBuilder()
                            .setInput(sparkConversionRelation(rel.getFilter().getInput())))
                    .build();
        }
        if (rel.hasSort()) {
            return rel.toBuilder()
                    .setSort(rel.getSort().toBuilder()
                            .setInput(sparkConversionRelation(rel.getSort().getInput())))
                    .build();
        }
        if (rel.hasAggregate()) {
            AggregateRel.Builder aggregate = rel.getAggregate().toBuilder()
                    .setInput(sparkConversionRelation(rel.getAggregate().getInput()));
            if (aggregate.getGroupingsCount() == 0) {
                aggregate.addGroupings(AggregateRel.Grouping.newBuilder());
            }
            return rel.toBuilder().setAggregate(aggregate).build();
        }
        return rel;
    }

    private static Plan replaceRootRead(Plan plan, ReadRel read) {
        PlanRel relation = plan.getRelations(0);
        RelRoot root = relation.getRoot();
        Rel input = replaceRead(root.getInput(), read);
        return plan.toBuilder()
                .setRelations(
                        0,
                        relation.toBuilder()
                                .setRoot(root.toBuilder().setInput(input))
                                .build())
                .build();
    }

    private static Rel replaceRead(Rel rel, ReadRel read) {
        if (rel.hasRead()) {
            return rel.toBuilder().setRead(read).build();
        }
        if (rel.hasProject()) {
            return rel.toBuilder()
                    .setProject(rel.getProject().toBuilder()
                            .setInput(replaceRead(rel.getProject().getInput(), read)))
                    .build();
        }
        if (rel.hasFilter()) {
            return rel.toBuilder()
                    .setFilter(rel.getFilter().toBuilder()
                            .setInput(replaceRead(rel.getFilter().getInput(), read)))
                    .build();
        }
        if (rel.hasAggregate()) {
            return rel.toBuilder()
                    .setAggregate(rel.getAggregate().toBuilder()
                            .setInput(replaceRead(rel.getAggregate().getInput(), read)))
                    .build();
        }
        if (rel.hasSort()) {
            return rel.toBuilder()
                    .setSort(rel.getSort().toBuilder()
                            .setInput(replaceRead(rel.getSort().getInput(), read)))
                    .build();
        }
        throw new UnsupportedOperationException(
                "Unsupported Substrait relation: " + rel.getRelTypeCase());
    }

    private static ValidatedPlan validatePlan(byte[] protobuf) {
        Objects.requireNonNull(protobuf, "protobuf");
        Plan plan;
        try {
            plan = Plan.parseFrom(protobuf);
        } catch (IOException e) {
            throw new IllegalArgumentException("Invalid Substrait Protobuf plan", e);
        }
        if (plan.getRelationsCount() != 1) {
            throw new UnsupportedOperationException("Exactly one Substrait relation root is required");
        }
        PlanRel planRel = plan.getRelations(0);
        if (!planRel.hasRoot()
                || planRel.getDetachedExpressionsCount() != 0
                || planRel.getDetachedRelsCount() != 0) {
            throw new UnsupportedOperationException("A single non-detached Substrait root is required");
        }
        ReadRel read = validateSubstraitRelation(planRel.getRoot().getInput());
        String tableName = null;
        if (read.getReadTypeCase() == ReadRel.ReadTypeCase.NAMED_TABLE) {
            if (read.getNamedTable().getNamesCount() != 1) {
                throw new IllegalArgumentException("A single temporary-view NamedTable name is required");
            }
            tableName = read.getNamedTable().getNames(0);
            validateLogicalName(tableName);
        } else if (read.getReadTypeCase() == ReadRel.ReadTypeCase.LOCAL_FILES) {
            validateLocalFiles(read.getLocalFiles());
        } else {
            throw new UnsupportedOperationException(
                    "Unsupported Substrait read type: " + read.getReadTypeCase());
        }
        if (!read.hasBaseSchema()
                || read.getBaseSchema().getNamesCount()
                        != read.getBaseSchema().getStruct().getTypesCount()) {
            throw new UnsupportedOperationException("Input reads require a complete base schema");
        }
        return new ValidatedPlan(plan, read, tableName);
    }

    private static ReadRel validateSubstraitRelation(Rel rel) {
        if (rel.hasProject()) {
            return validateSubstraitRelation(rel.getProject().getInput());
        }
        if (rel.hasFilter()) {
            return validateSubstraitRelation(rel.getFilter().getInput());
        }
        if (rel.hasAggregate()) {
            return validateSubstraitRelation(rel.getAggregate().getInput());
        }
        if (rel.hasSort()) {
            return validateSubstraitRelation(rel.getSort().getInput());
        }
        if (rel.hasRead()) {
            ReadRel read = rel.getRead();
            if (read.hasFilter() || read.hasBestEffortFilter() || read.hasProjection()) {
                throw new UnsupportedOperationException(
                        "Read filters and projections must use Filter/Project relations");
            }
            return read;
        }
        throw new UnsupportedOperationException(
                "Unsupported Substrait relation: " + rel.getRelTypeCase());
    }

    private static byte[] readAuthorizedFile(LocalFilePolicy policy, RunLimits limits) {
        if (policy.length() >= Integer.MAX_VALUE) {
            throw new IllegalArgumentException("Authorized LocalFiles input exceeds the Java buffer limit");
        }
        if (policy.length() > limits.maxInputBytes()) {
            throw new IllegalArgumentException("Authorized LocalFiles input exceeds maxInputBytes");
        }
        try {
            BasicFileAttributes before = Files.readAttributes(
                    policy.path(), BasicFileAttributes.class, LinkOption.NOFOLLOW_LINKS);
            requireRegularFile(before, policy.length());
            byte[] bytes;
            try (InputStream input = Files.newInputStream(policy.path())) {
                bytes = input.readNBytes((int) policy.length() + 1);
            }
            BasicFileAttributes after = Files.readAttributes(
                    policy.path(), BasicFileAttributes.class, LinkOption.NOFOLLOW_LINKS);
            requireRegularFile(after, policy.length());
            if (bytes.length != policy.length()) {
                throw new IllegalArgumentException("Authorized LocalFiles length changed while reading");
            }
            Blake3Digest digest = new Blake3Digest(32);
            digest.update(bytes, 0, bytes.length);
            byte[] actual = new byte[32];
            digest.doFinal(actual, 0);
            if (!MessageDigest.isEqual(actual, HexFormat.of().parseHex(policy.blake3()))) {
                throw new IllegalArgumentException("Authorized LocalFiles digest mismatch");
            }
            return bytes;
        } catch (IOException e) {
            throw new UncheckedIOException("Cannot read authorized LocalFiles input", e);
        }
    }

    private static void requireRegularFile(BasicFileAttributes attributes, long expectedLength) {
        if (!attributes.isRegularFile()) {
            throw new IllegalArgumentException("Authorized LocalFiles path is not a regular file");
        }
        if (attributes.size() != expectedLength) {
            throw new IllegalArgumentException("Authorized LocalFiles length changed");
        }
    }

    private static String requireNamedTable(ValidatedPlan validated) {
        if (validated.tableName() == null) {
            throw new IllegalArgumentException("LocalFiles require an explicit LocalFilePolicy");
        }
        return validated.tableName();
    }

    private static void validateLocalFiles(ReadRel.LocalFiles localFiles) {
        if (localFiles.getItemsCount() != 1) {
            throw new IllegalArgumentException("LocalFiles requires exactly one authorized file");
        }
        ReadRel.LocalFiles.FileOrFiles file = localFiles.getItems(0);
        if (file.getPathTypeCase() != ReadRel.LocalFiles.FileOrFiles.PathTypeCase.URI_FILE) {
            throw new IllegalArgumentException(
                    "LocalFiles glob, directory and scheme-less paths are forbidden: "
                            + file.getPathTypeCase());
        }
        validateFileUri(file.getUriFile());
        if (!file.hasExtension()) {
            throw new UnsupportedOperationException(
                    "Spark LocalFiles requires a typed extension file format");
        }
        if (file.getPartitionIndex() != 0 || file.getStart() != 0 || file.getLength() != 0) {
            throw new IllegalArgumentException("LocalFiles requires one complete file without slices");
        }
    }

    private static URI validateFileUri(String value) {
        Objects.requireNonNull(value, "uri");
        URI uri;
        try {
            uri = new URI(value);
        } catch (URISyntaxException e) {
            throw new IllegalArgumentException("Invalid LocalFiles URI", e);
        }
        if (!value.startsWith("file://")
                || !"file".equals(uri.getScheme())
                || (uri.getRawAuthority() != null && !uri.getRawAuthority().isEmpty())
                || uri.getRawQuery() != null
                || uri.getRawFragment() != null
                || uri.getPath() == null
                || !uri.getPath().startsWith("/")) {
            throw new IllegalArgumentException("LocalFiles requires one absolute local file:// URI");
        }
        String path = uri.getPath();
        if (path.indexOf('*') >= 0
                || path.indexOf('?') >= 0
                || path.indexOf('[') >= 0
                || path.indexOf(']') >= 0) {
            throw new IllegalArgumentException("LocalFiles glob paths are forbidden");
        }
        return uri;
    }

    private String requireAuthorizedTempView(String tableName) {
        validateLogicalName(tableName);
        try {
            if (!spark.catalog().tableExists(tableName)
                    || !spark.catalog().getTable(tableName).isTemporary()) {
                throw new IllegalArgumentException(
                        "Unauthorized NamedTable; an existing temporary view is required: " + tableName);
            }
        } catch (AnalysisException e) {
            throw new IllegalArgumentException("Unauthorized NamedTable: " + tableName, e);
        }
        return tableName;
    }

    private static void validateLogicalName(String tableName) {
        Objects.requireNonNull(tableName, "namedTable");
        if (!TEMP_VIEW_NAME.matcher(tableName).matches()) {
            throw new IllegalArgumentException(
                    "Unauthorized NamedTable name or path: " + tableName);
        }
    }

    public record LocalFilePolicy(String uri, Path path, long length, String blake3) {
        public LocalFilePolicy {
            validateFileUri(uri);
            Objects.requireNonNull(path, "path");
            if (!path.isAbsolute()) {
                throw new IllegalArgumentException("LocalFilePolicy path must be absolute");
            }
            path = path.normalize();
            if (length < 0) {
                throw new IllegalArgumentException("LocalFilePolicy length must not be negative");
            }
            Objects.requireNonNull(blake3, "blake3");
            if (!BLAKE3_HEX.matcher(blake3).matches()) {
                throw new IllegalArgumentException(
                        "LocalFilePolicy blake3 must be 64 lowercase hexadecimal characters");
            }
        }
    }

    private record ValidatedPlan(Plan plan, ReadRel read, String tableName) {}

    public record StreamWindow(
            long windowId,
            long first,
            long last,
            NativeProgram.Backend backend,
            byte[] arrowIpc,
            Dataset<Row> loom) {}

    public record StreamResult(List<StreamWindow> windows, long windowCount, long sourceRows) {
        public StreamResult {
            windows = List.copyOf(windows);
        }
    }

    public record Execution(
            byte[] protobuf,
            byte[] arrowIpc,
            Dataset<Row> loom,
            Dataset<Row> sparkNative,
            Provider provider,
            String fallbackReason,
            SupportComponent fallbackComponent) {
        public Execution {
            Objects.requireNonNull(sparkNative, "sparkNative");
            Objects.requireNonNull(provider, "provider");
            Objects.requireNonNull(fallbackComponent, "fallbackComponent");
            if (provider == Provider.LOOM_JIT) {
                Objects.requireNonNull(protobuf, "protobuf");
                Objects.requireNonNull(arrowIpc, "arrowIpc");
                Objects.requireNonNull(loom, "loom");
                if (fallbackReason != null || fallbackComponent != SupportComponent.NONE) {
                    throw new IllegalArgumentException("Loom JIT execution has no fallback diagnostic");
                }
            } else {
                Objects.requireNonNull(fallbackReason, "fallbackReason");
                if (fallbackComponent == SupportComponent.NONE) {
                    throw new IllegalArgumentException("Spark native fallback requires a support component");
                }
            }
        }

        public Dataset<Row> result() {
            return provider == Provider.LOOM_JIT ? loom : sparkNative;
        }

        public String explain() {
            return provider == Provider.LOOM_JIT
                    ? "Loom JIT: whole-plan execution"
                    : "Spark native (" + fallbackComponent.wireName() + "): " + fallbackReason;
        }
    }
}
