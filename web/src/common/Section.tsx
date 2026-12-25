// Purpose: A titled list with adding, editing and deleting, as the admin pages of Zenith show one.
// Caller: the secrets, custom kinds and Git sync pages.
// Dependencies: @grafana/ui.
// Side effects: none of its own, what is done is given by the page.
import { type ReactNode, useState } from 'react';

import { t } from '@grafana/i18n';
import {
  Button,
  type CellProps,
  Combobox,
  type Column,
  ConfirmModal,
  Field,
  Input,
  InteractiveTable,
  Modal,
  Stack,
  Text,
  TextArea,
} from '@grafana/ui';

export interface FieldSpec {
  key: string;
  label: string;
  kind?: 'password' | 'area';
  options?: Array<{ value: string; label: string }>;
  required?: boolean;
  /** Shown but not to be changed. */
  fixed?: boolean;
}

export type Values = Record<string, string>;

interface FormProps {
  title: string;
  inputs: FieldSpec[];
  initial: Values;
  onSave: (values: Values) => Promise<unknown>;
  onDismiss: () => void;
}

/** Stays open when saving is refused, the server's reason being shown by the request itself. */
export function FormModal({ title, inputs, initial, onSave, onDismiss }: FormProps) {
  const [values, setValues] = useState(initial);
  const [busy, setBusy] = useState(false);
  const set = (key: string, value: string) => setValues((before) => ({ ...before, [key]: value }));

  return (
    <Modal isOpen title={title} onDismiss={onDismiss}>
      <form
        onSubmit={async (event) => {
          event.preventDefault();
          setBusy(true);
          try {
            await onSave(values);
            onDismiss();
          } finally {
            setBusy(false);
          }
        }}
      >
        {inputs.map(({ key, label, kind, options, required, fixed }) => (
          <Field key={key} label={label} htmlFor={key}>
            {options ? (
              <Combobox
                id={key}
                options={options}
                value={values[key] ?? options[0]?.value}
                disabled={fixed}
                onChange={(picked) => set(key, picked.value)}
              />
            ) : kind === 'area' ? (
              <TextArea
                id={key}
                rows={8}
                required={required}
                value={values[key] ?? ''}
                onChange={(e) => set(key, e.currentTarget.value)}
              />
            ) : (
              <Input
                id={key}
                type={kind ?? 'text'}
                autoComplete="off"
                required={required}
                disabled={fixed}
                value={values[key] ?? ''}
                onChange={(e) => set(key, e.currentTarget.value)}
              />
            )}
          </Field>
        ))}
        <Modal.ButtonRow>
          <Button variant="secondary" fill="outline" onClick={onDismiss}>
            {t('zenith.common.cancel', 'Cancel')}
          </Button>
          <Button type="submit" disabled={busy}>
            {t('zenith.common.save', 'Save')}
          </Button>
        </Modal.ButtonRow>
      </form>
    </Modal>
  );
}

interface SectionProps<T extends object> {
  title: string;
  add: string;
  empty: string;
  rows: T[];
  columns: Array<[string, string, (row: T) => ReactNode]>;
  rowId: (row: T) => string;
  onAdd: () => void;
  onDelete: (row: T) => Promise<unknown>;
  /** Buttons of a row, before deleting. */
  actions?: (row: T) => ReactNode;
}

export function Section<T extends object>(props: SectionProps<T>) {
  const { title, add, empty, rows, rowId, onAdd, onDelete, actions } = props;
  const [doomed, setDoomed] = useState<T>();
  const columns: Array<Column<T>> = [
    ...props.columns.map(([id, header, show]) => ({
      id,
      header,
      cell: ({ row }: CellProps<T>) => <>{show(row.original)}</>,
    })),
    {
      id: 'actions',
      header: '',
      disableGrow: true,
      cell: ({ row }: CellProps<T>) => (
        <Stack gap={1} wrap="nowrap">
          {actions?.(row.original)}
          <Button
            variant="destructive"
            size="sm"
            icon="trash-alt"
            aria-label={t('zenith.common.delete', 'Delete')}
            onClick={() => setDoomed(row.original)}
          />
        </Stack>
      ),
    },
  ];

  return (
    <Stack direction="column" gap={2}>
      <Stack justifyContent="space-between" alignItems="center">
        <Text element="h2" variant="h4">
          {title}
        </Text>
        <Button icon="plus" onClick={onAdd}>
          {add}
        </Button>
      </Stack>
      {rows.length === 0 ? (
        <Text color="secondary">{empty}</Text>
      ) : (
        <InteractiveTable columns={columns} data={rows} getRowId={rowId} />
      )}
      <ConfirmModal
        isOpen={Boolean(doomed)}
        title={t('zenith.common.delete', 'Delete')}
        body={t('zenith.common.delete-body', 'Are you sure you want to delete {{name}}?', {
          name: doomed && rowId(doomed),
        })}
        confirmText={t('zenith.common.delete', 'Delete')}
        onDismiss={() => setDoomed(undefined)}
        onConfirm={async () => {
          if (doomed) {
            await onDelete(doomed);
            setDoomed(undefined);
          }
        }}
      />
    </Stack>
  );
}
