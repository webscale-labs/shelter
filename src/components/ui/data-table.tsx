"use client"

import * as React from "react"
import {
  columnFilteringFeature,
  columnVisibilityFeature,
  createFilteredRowModel,
  createPaginatedRowModel,
  createSortedRowModel,
  filterFn_includesString,
  globalFilteringFeature,
  rowPaginationFeature,
  rowSelectionFeature,
  rowSortingFeature,
  sortFn_alphanumeric,
  sortFn_basic,
  sortFn_datetime,
  sortFn_text,
  tableFeatures,
  useTable,
} from "@tanstack/react-table"
import type { ColumnDef, ReactTable, RowData, TableOptions } from "@tanstack/react-table"
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon"
import Columns3CogIcon from "@hugeicons/core-free-icons/Columns3CogIcon"
import { HugeiconsIcon } from "@hugeicons/react"

import { AnimatedNumber } from "@/components/ui/animated-number"
import { Button } from "@/components/ui/button"
import { Checkbox } from "@/components/ui/checkbox"
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { Input } from "@/components/ui/input"
import {
  Pagination,
  PaginationContent,
  PaginationEllipsis,
  PaginationItem,
  PaginationLink,
  PaginationNext,
  PaginationPrevious,
  getPaginationPages,
} from "@/components/ui/pagination"
import {
  Table,
  TableBody,
  TableCaption,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
  TableSortHead,
  TableSortRow,
} from "@/components/ui/table"
import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "@/components/ui/tooltip"
import { cn } from "@/lib/utils"

type DataTableColumnMeta = {
  label?: string
  align?: "start" | "end"
  headerClassName?: string
  cellClassName?: string
}

const dataTableFeatures = tableFeatures({
  columnFilteringFeature,
  globalFilteringFeature,
  rowSortingFeature,
  rowSelectionFeature,
  columnVisibilityFeature,
  rowPaginationFeature,
  filteredRowModel: createFilteredRowModel(),
  sortedRowModel: createSortedRowModel(),
  paginatedRowModel: createPaginatedRowModel(),
  filterFns: { includesString: filterFn_includesString },
  sortFns: {
    alphanumeric: sortFn_alphanumeric,
    text: sortFn_text,
    basic: sortFn_basic,
    datetime: sortFn_datetime,
  },
  columnMeta: {} as DataTableColumnMeta,
})

type DataTableFeatures = typeof dataTableFeatures
type DataTableInstance<TData extends RowData> = ReactTable<DataTableFeatures, TData>
type DataTableColumnDef<TData extends RowData, TValue = unknown> = ColumnDef<DataTableFeatures, TData, TValue>
type DataTableOptions<TData extends RowData> = Omit<TableOptions<DataTableFeatures, TData>, "features" | "getRowId"> & {
  getRowId: NonNullable<TableOptions<DataTableFeatures, TData>["getRowId"]>
}

/** Internal state is the default. Pair controlled state slices with their onChange callbacks, or pass atoms. */
function useDataTable<TData extends RowData>(options: DataTableOptions<TData>): DataTableInstance<TData> {
  return useTable({
    globalFilterFn: "includesString",
    enableSortingRemoval: false,
    ...options,
    features: dataTableFeatures,
  })
}

/** The header selects only the current page. Selection elsewhere is preserved. */
function createDataTableSelectionColumn<TData extends RowData>(
  getRowLabel: (row: TData) => string
): DataTableColumnDef<TData> {
  return {
    id: "select",
    enableSorting: false,
    enableHiding: false,
    enableGlobalFilter: false,
    meta: { label: "Selection", headerClassName: "w-10", cellClassName: "w-10" },
    header: ({ table }) => (
      <Checkbox
        aria-label="Select all rows on this page"
        checked={table.getIsAllPageRowsSelected()}
        indeterminate={!table.getIsAllPageRowsSelected() && table.getIsSomePageRowsSelected()}
        disabled={!table.getRowModel().rows.some((row) => row.getCanSelect())}
        onCheckedChange={(checked) => table.toggleAllPageRowsSelected(checked)}
      />
    ),
    cell: ({ row }) => (
      <Checkbox
        aria-label={`Select ${getRowLabel(row.original)}`}
        checked={row.getIsSelected()}
        disabled={!row.getCanSelect()}
        onCheckedChange={(checked) => row.toggleSelected(checked)}
      />
    ),
  }
}

// Body measurements track the reserved height and the current rows at one page size.
type DataTableBodyHeight = { pageSize: number; reserved: number; rows: number }

function DataTable<TData extends RowData>({
  table,
  emptyState = "No results. Try a different search.",
  caption,
  ...props
}: Omit<React.ComponentProps<typeof Table>, "children"> & {
  table: DataTableInstance<TData>
  emptyState?: React.ReactNode
  caption?: React.ReactNode
}) {
  const rows = table.getRowModel().rows
  const pageSize = table.state.pagination.pageSize
  const columnCount = Math.max(1, table.getVisibleLeafColumns().length)
  const bodyRef = React.useRef<HTMLTableSectionElement>(null)
  const spacerRef = React.useRef<HTMLTableRowElement>(null)
  const [bodyHeight, setBodyHeight] = React.useState<DataTableBodyHeight | null>(null)

  // Short pages reserve the previous body height without stretching their rows.
  React.useLayoutEffect(() => {
    const body = bodyRef.current
    if (!body || rows.length === 0) return
    const measure = () => {
      const rowsHeight = body.offsetHeight - (spacerRef.current?.offsetHeight ?? 0)
      setBodyHeight((current) => {
        const samePageSize = current?.pageSize === pageSize
        const reserved = samePageSize && rows.length < pageSize ? Math.max(current.reserved, rowsHeight) : rowsHeight
        return samePageSize && current.reserved === reserved && current.rows === rowsHeight
          ? current
          : { pageSize, reserved, rows: rowsHeight }
      })
    }
    measure()
    const observer = new ResizeObserver(measure)
    observer.observe(body)
    return () => observer.disconnect()
  }, [rows, pageSize])

  const reserve = bodyHeight?.pageSize === pageSize ? bodyHeight : null
  const spacerHeight = reserve && rows.length > 0 ? reserve.reserved - reserve.rows : 0

  return (
    <Table {...props}>
      {caption && <TableCaption>{caption}</TableCaption>}
      <TableHeader>
        {table.getHeaderGroups().map((group) => (
          <TableRow key={group.id}>
            {group.headers.map((header) => {
              const column = header.column
              const meta = column.columnDef.meta
              const content = header.isPlaceholder ? null : <table.FlexRender header={header} />
              if (!header.isPlaceholder && header.subHeaders.length === 0 && column.getCanSort()) {
                return (
                  <TableSortHead
                    key={header.id}
                    scope="col"
                    colSpan={header.colSpan}
                    direction={column.getIsSorted() || null}
                    onSort={(direction) => column.toggleSorting(direction === "desc")}
                    align={meta?.align}
                    className={meta?.headerClassName}
                  >
                    {content}
                  </TableSortHead>
                )
              }
              return (
                <TableHead
                  key={header.id}
                  scope={header.subHeaders.length > 0 ? "colgroup" : "col"}
                  colSpan={header.colSpan}
                  className={cn(meta?.align === "end" && "text-end", meta?.headerClassName)}
                >
                  {content}
                </TableHead>
              )
            })}
          </TableRow>
        ))}
      </TableHeader>
      <TableBody ref={bodyRef}>
        {rows.length ? rows.map((row) => (
          <TableSortRow
            key={row.id}
            data-state={row.getIsSelected() ? "selected" : undefined}
            // Only sorting asks Motion to measure row positions. Filtering and paging do not animate rows.
            layoutDependency={table.state.sorting}
          >
            {row.getVisibleCells().map((cell) => (
              <TableCell
                key={cell.id}
                className={cn(cell.column.columnDef.meta?.align === "end" && "text-end", cell.column.columnDef.meta?.cellClassName)}
              >
                <table.FlexRender cell={cell} />
              </TableCell>
            ))}
          </TableSortRow>
        )) : (
          <TableRow>
            <TableCell
              colSpan={columnCount}
              style={reserve ? { height: reserve.reserved } : undefined}
              className="h-32 text-center text-muted-foreground"
            >
              {emptyState}
            </TableCell>
          </TableRow>
        )}
        {spacerHeight > 0 && (
          <tr ref={spacerRef} aria-hidden data-slot="data-table-spacer">
            <td colSpan={columnCount} style={{ height: spacerHeight }} className="p-0" />
          </tr>
        )}
      </TableBody>
    </Table>
  )
}

function DataTableColumnVisibility<TData extends RowData>({
  table,
  "aria-label": label = "Columns",
  ...props
}: Omit<React.ComponentProps<typeof Button>, "children"> & { table: DataTableInstance<TData> }) {
  const columns = table.getAllLeafColumns().filter((column) => column.getCanHide())
  const visibleCount = table.getVisibleLeafColumns().length

  return (
    <DropdownMenu>
      <Tooltip>
        <TooltipTrigger
          render={
            <DropdownMenuTrigger render={<Button type="button" variant="secondary" size="icon" aria-label={label} {...props} />} />
          }
        >
          <HugeiconsIcon icon={Columns3CogIcon} aria-hidden strokeWidth={2} />
        </TooltipTrigger>
        <TooltipContent>{label}</TooltipContent>
      </Tooltip>
      <DropdownMenuContent align="end">
        {columns.map((column) => (
          <DropdownMenuCheckboxItem
            key={column.id}
            checked={column.getIsVisible()}
            disabled={column.getIsVisible() && visibleCount <= 1}
            onCheckedChange={(checked) => column.toggleVisibility(checked)}
          >
            {column.columnDef.meta?.label ?? (typeof column.columnDef.header === "string" ? column.columnDef.header : column.id)}
          </DropdownMenuCheckboxItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

function DataTableSelectionSummary<TData extends RowData>({
  table,
  className,
  ...props
}: React.ComponentProps<"span"> & { table: DataTableInstance<TData> }) {
  const count = table.getSelectedRowIds().length
  return (
    <span data-slot="data-table-selection-summary" role="status" aria-atomic="true" className={cn("whitespace-nowrap text-caption text-muted-foreground", className)} {...props}>
      <AnimatedNumber value={count} /> selected
    </span>
  )
}

type DataTableBulkActionContext<TData> = {
  selectedRowIds: string[]
  /** Available selected records. With server pagination, this contains only loaded records. */
  selectedRows: TData[]
}

function DataTableToolbar<TData extends RowData>({
  table,
  filterLabel = "Search rows",
  filterPlaceholder = "Search…",
  bulkActions,
  children,
  className,
  ...props
}: React.ComponentProps<"div"> & {
  table: DataTableInstance<TData>
  filterLabel?: string
  filterPlaceholder?: string
  bulkActions?: (context: DataTableBulkActionContext<TData>) => React.ReactNode
}) {
  const selectedRowIds = table.getSelectedRowIds()
  const selected = selectedRowIds.length > 0
  const filterRef = React.useRef<HTMLInputElement>(null)
  const bulkRef = React.useRef<HTMLDivElement>(null)

  // Return focus to search when the selected action closes.
  React.useLayoutEffect(() => {
    if (!selected && bulkRef.current?.contains(document.activeElement)) filterRef.current?.focus()
  }, [selected])

  return (
    <div data-slot="data-table-toolbar" className={cn("flex flex-wrap items-center gap-2", className)} {...props}>
      <Input
        ref={filterRef}
        type="search"
        aria-label={filterLabel}
        placeholder={filterPlaceholder}
        value={table.state.globalFilter ?? ""}
        onChange={(event) => {
          table.setGlobalFilter(event.target.value)
          table.setPageIndex(0)
        }}
        className="w-48 flex-1 sm:max-w-60"
      />
      <TooltipProvider>
        <div className="ms-auto flex items-center">
          <div className="me-2 flex items-center gap-2 empty:hidden">{children}</div>
          <div
            ref={bulkRef}
            data-slot="data-table-bulk-actions"
            aria-hidden={!selected || undefined}
            inert={!selected || undefined}
            className={cn(
              "grid min-w-0 grid-cols-[0fr] opacity-0 transition-[grid-template-columns,opacity] duration-base ease-linear",
              selected && "grid-cols-[1fr] opacity-100"
            )}
            onClick={(event) => {
              const action = (event.target as Element).closest("button")
              requestAnimationFrame(() => {
                if (action?.disabled && document.activeElement === document.body) filterRef.current?.focus()
              })
            }}
          >
            <div className="flex min-w-0 justify-end overflow-hidden">
              <div
                className={cn(
                  "flex shrink-0 items-center gap-2 pe-2 transition-transform duration-base ease-linear",
                  // Hidden actions wait past the inline end and slide in from there.
                  selected ? "translate-x-0" : "translate-x-full rtl:-translate-x-full"
                )}
              >
                <DataTableSelectionSummary table={table} />
                {bulkActions?.({ selectedRowIds, selectedRows: table.getSelectedRowModel().flatRows.map((row) => row.original) })}
                <Tooltip>
                  <TooltipTrigger
                    render={
                      <Button
                        type="button"
                        variant="ghost"
                        size="icon"
                        aria-label="Clear selection"
                        disabled={!selected}
                        onClick={() => table.resetRowSelection(true)}
                      />
                    }
                  >
                    <HugeiconsIcon icon={Cancel01Icon} aria-hidden strokeWidth={2} />
                  </TooltipTrigger>
                  <TooltipContent>Clear selection</TooltipContent>
                </Tooltip>
              </div>
            </div>
          </div>
          <DataTableColumnVisibility table={table} />
        </div>
      </TooltipProvider>
    </div>
  )
}

function DataTablePagination<TData extends RowData>({
  table,
  className,
  ...props
}: React.ComponentProps<"div"> & { table: DataTableInstance<TData> }) {
  const page = table.state.pagination.pageIndex + 1
  const pageCount = table.getPageCount()

  return (
    <div data-slot="data-table-pagination" className={cn("flex w-full flex-wrap items-center justify-between gap-3", className)} {...props}>
      <p className="text-caption text-muted-foreground">
        <AnimatedNumber value={table.getRowCount()} /> rows
        <span className="mx-2" aria-hidden>·</span>
        {pageCount === 0 ? "No pages" : <>Page <AnimatedNumber value={page} />{pageCount > 0 && <> of <AnimatedNumber value={pageCount} /></>}</>}
      </p>
      <Pagination aria-label="Table pagination" className="ms-auto w-auto justify-end">
        <PaginationContent>
          <PaginationItem>
            <PaginationPrevious disabled={!table.getCanPreviousPage()} onClick={() => table.previousPage()} />
          </PaginationItem>
          {getPaginationPages(page, pageCount, 0).map((item) => (
            <PaginationItem key={item}>
              {typeof item === "number" ? (
                <PaginationLink
                  aria-label={`Go to page ${item}`}
                  isActive={item === page}
                  onClick={() => table.setPageIndex(item - 1)}
                >
                  {item}
                </PaginationLink>
              ) : <PaginationEllipsis />}
            </PaginationItem>
          ))}
          <PaginationItem>
            <PaginationNext disabled={!table.getCanNextPage()} onClick={() => table.nextPage()} />
          </PaginationItem>
        </PaginationContent>
      </Pagination>
    </div>
  )
}

export {
  DataTable,
  DataTableToolbar,
  DataTableColumnVisibility,
  DataTableSelectionSummary,
  DataTablePagination,
  createDataTableSelectionColumn,
  useDataTable,
  dataTableFeatures,
  type DataTableFeatures,
  type DataTableInstance,
  type DataTableOptions,
  type DataTableColumnDef,
  type DataTableColumnMeta,
  type DataTableBulkActionContext,
}
