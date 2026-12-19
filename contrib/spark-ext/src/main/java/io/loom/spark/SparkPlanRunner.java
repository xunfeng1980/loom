package io.loom.spark;

import io.substrait.plan.PlanProtoConverter;
import io.substrait.plan.ProtoPlanConverter;
import com.google.protobuf.Descriptors;
import com.google.protobuf.Message;
import io.substrait.proto.Expression;
import io.substrait.proto.FilterRel;
import io.substrait.proto.Plan;
import io.substrait.proto.PlanRel;
import io.substrait.proto.ProjectRel;
import io.substrait.proto.ReadRel;
import io.substrait.proto.Rel;
import io.substrait.proto.SimpleExtensionDeclaration;
import io.substrait.proto.SimpleExtensionURN;
import io.substrait.proto.RelRoot;
import io.substrait.proto.Type;
import io.substrait.proto.Version;
import io.substrait.spark.logical.ToLogicalPlan;
import io.substrait.spark.logical.ToSubstraitRel;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Optional;
import java.util.regex.Pattern;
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
import org.apache.spark.sql.catalyst.plans.logical.Filter;
import org.apache.spark.sql.catalyst.plans.logical.LocalRelation;
import org.apache.spark.sql.catalyst.plans.logical.LogicalPlan;
import org.apache.spark.sql.catalyst.plans.logical.Project;
import org.apache.spark.sql.execution.LogicalRDD;
import org.apache.spark.sql.types.DataType;
import org.apache.spark.sql.types.DataTypes;
import org.apache.spark.sql.types.StructField;
import org.apache.spark.sql.types.StructType;

public final class SparkPlanRunner {
    private static final Pattern TEMP_VIEW_NAME = Pattern.compile("[A-Za-z_][A-Za-z0-9_]*");

    private final SparkSession spark;

    public SparkPlanRunner(SparkSession spark) {
        this.spark = Objects.requireNonNull(spark, "spark");
    }

    public byte[] toProtobuf(Dataset<Row> query, String namedTable) {
        Objects.requireNonNull(query, "query");
        requireAuthorizedTempView(namedTable);
        LogicalPlan optimized = query.queryExecution().optimizedPlan();
        validateSparkRelation(optimized);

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
        requireAuthorizedTempView(validated.tableName());
        LogicalPlan logical = new ToLogicalPlan(spark)
                .convert(new ProtoPlanConverter().from(validated.plan()));
        if (!(spark instanceof org.apache.spark.sql.classic.SparkSession classic)) {
            throw new UnsupportedOperationException("Spark 4 classic SparkSession is required");
        }
        return org.apache.spark.sql.classic.Dataset.ofRows(classic, logical);
    }

    public Dataset<Row> runLoom(byte[] protobuf, RunLimits limits) {
        Objects.requireNonNull(limits, "limits");
        ValidatedPlan validated = validatePlan(protobuf);
        String tableName = requireAuthorizedTempView(validated.tableName());
        byte[] input = packNamedTableInput(validated.read(), tableName, limits);
        byte[] arrowIpc;
        try (NativeProgram program = NativeProgram.load(protobuf)) {
            arrowIpc = program.run(Optional.of(tableName), input, limits);
        }
        return fromArrowIpc(arrowIpc);
    }

    public Execution run(Dataset<Row> query, String namedTable, RunLimits limits) {
        byte[] protobuf = toProtobuf(query, namedTable);
        ValidatedPlan validated = validatePlan(protobuf);
        byte[] input = packNamedTableInput(validated.read(), validated.tableName(), limits);
        byte[] arrowIpc;
        try (NativeProgram program = NativeProgram.load(protobuf)) {
            arrowIpc = program.run(Optional.of(validated.tableName()), input, limits);
        }
        return new Execution(protobuf, arrowIpc, fromArrowIpc(arrowIpc), toSparkDataset(protobuf));
    }

    public Dataset<Row> fromArrowIpc(byte[] arrowIpc) {
        Objects.requireNonNull(arrowIpc, "arrowIpc");
        try (RootAllocator allocator = new RootAllocator(Long.MAX_VALUE);
                ArrowStreamReader reader =
                        new ArrowStreamReader(new ByteArrayInputStream(arrowIpc), allocator)) {
            VectorSchemaRoot root = reader.getVectorSchemaRoot();
            List<FieldVector> vectors = root.getFieldVectors();
            StructType schema = toSparkSchema(root.getSchema().getFields(), vectors);
            List<Row> rows = new ArrayList<>();
            while (reader.loadNextBatch()) {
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
            return spark.createDataFrame(rows, schema);
        } catch (IOException e) {
            throw new UncheckedIOException("Cannot decode Loom Arrow IPC output", e);
        }
    }

    private byte[] packNamedTableInput(ReadRel read, String tableName, RunLimits limits) {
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

        List<Row> rows = input.collectAsList();
        long byteCount = Math.multiplyExact((long) rows.size(), (long) rowWidth);
        if (limits.maxInputBytes() > 0 && byteCount > limits.maxInputBytes()) {
            throw new IllegalArgumentException("NamedTable input exceeds maxInputBytes");
        }
        if (byteCount > Integer.MAX_VALUE) {
            throw new IllegalArgumentException("NamedTable input exceeds the Java buffer limit");
        }
        ByteBuffer buffer = ByteBuffer.allocate((int) byteCount).order(ByteOrder.LITTLE_ENDIAN);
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
            } else if (message instanceof Expression.ScalarFunction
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

    private static void validateSparkRelation(LogicalPlan plan) {
        if (plan instanceof Project project) {
            validateSparkRelation(project.child());
        } else if (plan instanceof Filter filter) {
            validateSparkRelation(filter.child());
        } else if (!(plan instanceof LocalRelation) && !(plan instanceof LogicalRDD)) {
            throw new UnsupportedOperationException(
                    "Unsupported Spark relation: " + plan.getClass().getSimpleName());
        }
    }

    private static Rel rebindLocalRead(Rel rel, String namedTable) {
        if (rel.hasRead()) {
            ReadRel read = rel.getRead();
            if (!read.hasVirtualTable()) {
                throw new UnsupportedOperationException(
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
        throw new UnsupportedOperationException(
                "Unsupported Substrait relation from Spark: " + rel.getRelTypeCase());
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
        if (read.getReadTypeCase() != ReadRel.ReadTypeCase.NAMED_TABLE) {
            if (read.getReadTypeCase() == ReadRel.ReadTypeCase.LOCAL_FILES) {
                throw new UnsupportedOperationException("LocalFiles relations are unsupported");
            }
            throw new UnsupportedOperationException(
                    "Unsupported Substrait read type: " + read.getReadTypeCase());
        }
        if (read.getNamedTable().getNamesCount() != 1) {
            throw new IllegalArgumentException("A single temporary-view NamedTable name is required");
        }
        String tableName = read.getNamedTable().getNames(0);
        validateLogicalName(tableName);
        if (!read.hasBaseSchema()
                || read.getBaseSchema().getNamesCount()
                        != read.getBaseSchema().getStruct().getTypesCount()) {
            throw new UnsupportedOperationException("NamedTable requires a complete base schema");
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
        if (rel.hasRead()) {
            ReadRel read = rel.getRead();
            if (read.hasLocalFiles()) {
                throw new UnsupportedOperationException("LocalFiles relations are unsupported");
            }
            if (read.hasFilter() || read.hasBestEffortFilter() || read.hasProjection()) {
                throw new UnsupportedOperationException(
                        "Read filters and projections must use Filter/Project relations");
            }
            return read;
        }
        throw new UnsupportedOperationException(
                "Unsupported Substrait relation: " + rel.getRelTypeCase());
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

    private record ValidatedPlan(Plan plan, ReadRel read, String tableName) {}

    public record Execution(
            byte[] protobuf, byte[] arrowIpc, Dataset<Row> loom, Dataset<Row> sparkNative) {}
}
